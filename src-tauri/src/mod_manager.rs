use crate::instance::{resolve_game_dir, safe_path_name, version_dir};
use crate::modcn::{contains_chinese, load_modcn};
use crate::transaction_lock::{LockError, TransactionLock};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tauri::Emitter;
use zip::ZipArchive;

const MAX_MOD_ICON_BYTES: u64 = 256 * 1024;
const MAX_MOD_METADATA_BYTES: u64 = 256 * 1024;
const MODRINTH_PROJECTS_API: &str = "https://mod.mcimirror.top/modrinth/v2/projects";
const CURSEFORGE_MODS_API: &str = "https://mod.mcimirror.top/curseforge/v1/mods";

fn mod_mutation_locks() -> &'static Mutex<HashMap<String, Weak<TransactionLock>>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Weak<TransactionLock>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 下载、更新和删除共用实例 Mod 锁。
pub(crate) fn mod_mutation_lock(game_dir: &str, name: &str) -> Result<Arc<TransactionLock>, String> {
    use sha2::{Digest, Sha256};

    let safe_name = safe_path_name(name, "版本名")?;
    #[cfg(windows)]
    let key = crate::instance::scoped_task_key(game_dir, &safe_name);
    #[cfg(not(windows))]
    let key = {
        let instance_dir = version_dir(&resolve_game_dir(game_dir), &safe_name);
        instance_dir
            .canonicalize()
            .unwrap_or(instance_dir)
            .to_string_lossy()
            .replace('/', "\\")
    };

    let mut locks = mod_mutation_locks()
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    locks.retain(|_, lock| lock.strong_count() > 0);
    let root = resolve_game_dir(game_dir);
    let folder = root.join("launcher-data").join("instance-locks");
    let legacy = folder.join(format!("{:x}.lock", Sha256::digest(key.as_bytes())));
    #[cfg(windows)]
    let lock = {
        // 共享目录使用相对锁键，保留旧版锁。持全局锁期间不访问共享盘。
        let relative = crate::instance::relative_task_scope(&key);
        let shared = folder.join(format!("v2-{:x}.lock", Sha256::digest(relative.as_bytes())));
        Arc::new(TransactionLock::new(shared).with_legacy_path(legacy))
    };
    #[cfg(not(windows))]
    let lock = Arc::new(TransactionLock::new(legacy));
    locks.insert(key, Arc::downgrade(&lock));
    Ok(lock)
}

pub(crate) fn ensure_instance_not_running(game_dir: &str, name: &str) -> Result<(), String> {
    crate::instance::ensure_instance_published(&version_dir(&resolve_game_dir(game_dir), name))?;
    if crate::launch::is_instance_running(game_dir, name)? {
        return Err("当前实例正在启动或运行，请退出游戏后再修改 Mod".to_string());
    }
    Ok(())
}

#[derive(Serialize, Clone)]
pub struct ModInfo {
    pub file_name: String,
    #[serde(rename = "fileIdentity")]
    pub file_identity: String,
    pub cn_name: String,
    pub enabled: bool,
    pub size_kb: u64,
    pub icon_url: String,
    pub icon_urls: Vec<String>,
}

#[derive(Serialize)]
pub struct ModListResult {
    pub mods: Vec<ModInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Serialize, Clone)]
struct ModIconPatch {
    file_name: String,
    icon_url: String,
    icon_urls: Vec<String>,
}

#[derive(Serialize, Clone)]
struct ModListStreamEvent {
    request_id: String,
    name: String,
    status: String,
    mods: Vec<ModInfo>,
    icons: Vec<ModIconPatch>,
    message: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModIconCache {
    #[serde(default)]
    files: HashMap<String, ModIconCacheFile>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModIconCacheFile {
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    rel: String,
    #[serde(default)]
    sha1: String,
    #[serde(default)]
    modrinth_project_id: Option<String>,
    #[serde(default)]
    curseforge_project_id: Option<u32>,
}

#[derive(Clone, Default)]
struct ModIconSource {
    sha1: String,
    modrinth_project_id: Option<String>,
    curseforge_project_id: Option<u32>,
}

#[derive(Clone)]
struct OnlineIconRequest {
    file_name: String,
    source: ModIconSource,
}

#[tauri::command]
pub async fn list_mods(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
) -> Result<ModListResult, String> {
    tokio::task::spawn_blocking(move || {
        list_mods_blocking(&game_dir, &name, &expected_instance_identity)
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))?
}

/// 先发送文件列表，再补发图标。
#[tauri::command]
pub async fn stream_mods(
    app_handle: tauri::AppHandle,
    game_dir: String,
    name: String,
    request_id: String,
    expected_instance_identity: String,
) -> Result<usize, String> {
    tokio::task::spawn_blocking(move || {
        stream_mods_blocking(&app_handle, &game_dir, &name, &request_id, &expected_instance_identity)
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))?
}

fn require_list_instance(game_dir: &str, name: &str, expected: &str) -> Result<(), String> {
    let safe_name = safe_path_name(name, "版本名")?;
    let path = version_dir(&resolve_game_dir(game_dir), &safe_name);
    crate::mod_update::require_instance_directory_token(&path, expected)?;
    Ok(())
}

fn list_mods_blocking(
    game_dir: &str,
    name: &str,
    expected_instance_identity: &str,
) -> Result<ModListResult, String> {
    let mutation_lock = mod_mutation_lock(game_dir, name)?;
    let _mutation_guard = mutation_lock
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    require_list_instance(game_dir, name, expected_instance_identity)?;
    let (_, mods, warning) = collect_mod_infos(game_dir, name)?;
    require_list_instance(game_dir, name, expected_instance_identity)?;
    Ok(ModListResult { mods, warning })
}

fn stream_mods_blocking(
    app_handle: &tauri::AppHandle,
    game_dir: &str,
    name: &str,
    request_id: &str,
    expected_instance_identity: &str,
) -> Result<usize, String> {
    let mutation_lock = mod_mutation_lock(game_dir, name)?;
    let mutation_guard = mutation_lock
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    require_list_instance(game_dir, name, expected_instance_identity)?;
    let (mods_dir, mods, source_warning) = collect_mod_infos(game_dir, name)?;
    require_list_instance(game_dir, name, expected_instance_identity)?;
    if let Some(warning) = source_warning {
        emit_mod_list_stream(
            app_handle,
            request_id,
            name,
            "warning",
            Vec::new(),
            Vec::new(),
            &warning,
        );
    }
    let icon_sources = match load_mod_icon_sources(game_dir, name) {
        Ok(sources) => sources,
        Err(error) => {
            eprintln!("[mod] {}", error);
            emit_mod_list_stream(
                app_handle,
                request_id,
                name,
                "warning",
                Vec::new(),
                Vec::new(),
                &error,
            );
            HashMap::new()
        }
    };
    for chunk in mods.chunks(80) {
        emit_mod_list_stream(
            app_handle,
            request_id,
            name,
            "batch",
            chunk.to_vec(),
            Vec::new(),
            "",
        );
    }

    let mut icon_batch = Vec::new();
    let mut online_requests = Vec::new();
    for item in &mods {
        let path = mods_dir.join(&item.file_name);
        if let Some(icon_url) = read_mod_icon_url(&path) {
            if let Some(patch) = build_icon_patch(&item.file_name, vec![icon_url]) {
                icon_batch.push(patch);
            }
        } else if let Some(source) = icon_source_for_file(&icon_sources, &path) {
            online_requests.push(OnlineIconRequest {
                file_name: item.file_name.clone(),
                source,
            });
        }
        if icon_batch.len() >= 24 {
            emit_mod_list_stream(
                app_handle,
                request_id,
                name,
                "icon",
                Vec::new(),
                std::mem::take(&mut icon_batch),
                "",
            );
        }
    }
    if !icon_batch.is_empty() {
        emit_mod_list_stream(
            app_handle,
            request_id,
            name,
            "icon",
            Vec::new(),
            icon_batch,
            "",
        );
    }
    // 在线图标查询不再访问本地 Mod 文件，提前释放锁，避免阻塞更新和删除。
    drop(mutation_guard);
    for chunk in online_requests.chunks(80) {
        let icons = lookup_online_mod_icon_urls(chunk)
            .into_iter()
            .filter_map(|(file_name, urls)| build_icon_patch(&file_name, urls))
            .collect::<Vec<_>>();
        if !icons.is_empty() {
            emit_mod_list_stream(app_handle, request_id, name, "icon", Vec::new(), icons, "");
        }
    }
    emit_mod_list_stream(
        app_handle,
        request_id,
        name,
        "done",
        Vec::new(),
        Vec::new(),
        "",
    );
    // 命令返回完整文件数，前端可辨别漏掉的分块或结束事件。
    Ok(mods.len())
}

fn emit_mod_list_stream(
    app_handle: &tauri::AppHandle,
    request_id: &str,
    name: &str,
    status: &str,
    mods: Vec<ModInfo>,
    icons: Vec<ModIconPatch>,
    message: &str,
) {
    let _ = app_handle.emit(
        "mod-list-stream",
        ModListStreamEvent {
            request_id: request_id.to_string(),
            name: name.to_string(),
            status: status.to_string(),
            mods,
            icons,
            message: message.to_string(),
        },
    );
}

fn collect_mod_infos(
    game_dir: &str,
    name: &str,
) -> Result<(PathBuf, Vec<ModInfo>, Option<String>), String> {
    let dir = resolve_game_dir(&game_dir);
    let safe_name = safe_path_name(&name, "版本名")?;
    let instance_dir = version_dir(&dir, &safe_name);
    crate::instance::ensure_instance_published(&instance_dir)?;
    let mods_dir = instance_dir.join("mods");
    crate::downloader::fs::ensure_managed_path_safe(&mods_dir)?;
    // 普通列表和流式列表均在实例锁内恢复，不能把回档中间状态交给界面。
    let recovery = crate::mod_update::recover_mod_update_transaction_for_read(
        &dir, &safe_name, &mods_dir, false,
    )?;
    if !mods_dir.exists() {
        return Ok((mods_dir, vec![], recovery.source_warning));
    }

    let modcn_index = modcn_index();

    let mut mods = Vec::new();
    let mut diagnostics = Vec::new();
    let mut allow_legacy_zip = None;
    let entries = std::fs::read_dir(&mods_dir)
        .map_err(|error| format!("读取 Mod 目录失败 {}: {}", mods_dir.display(), error))?;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                diagnostics.push(format!("读取 Mod 目录项失败: {}", error));
                continue;
            }
        };
        let path = entry.path();
        match crate::mod_analyzer::is_plain_mod_file(&entry) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                diagnostics.push(error);
                continue;
            }
        }
        let fname = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let lower = fname.to_lowercase();
        let base_name = strip_disabled_suffix(&fname).unwrap_or(&fname);
        let is_legacy_zip = crate::mod_analyzer::is_zip_archive_name(base_name)
            && *allow_legacy_zip.get_or_insert_with(|| {
                crate::mod_analyzer::instance_accepts_legacy_forge_zip(&dir, &safe_name)
            });
        let is_mod = if is_legacy_zip {
            match crate::mod_analyzer::is_legacy_forge_zip_mod(&path) {
                Ok(is_mod) => is_mod,
                Err(error) => {
                    diagnostics.push(format!("无法核对旧版 Mod 文件 {}: {error}", path.display()));
                    continue;
                }
            }
        } else {
            crate::mod_analyzer::is_mod_archive_name(base_name, false)
        };
        if is_mod {
            let enabled = !lower.ends_with(".disabled");
            let file_identity = match crate::mod_update::regular_file_token(&path) {
                Ok(Some(identity)) => identity,
                Ok(None) => {
                    diagnostics.push(format!("Mod 文件已移除: {}", path.display()));
                    continue;
                }
                Err(error) => {
                    diagnostics.push(error);
                    continue;
                }
            };
            let size_kb = match entry.metadata() {
                Ok(metadata) => metadata.len() / 1024,
                Err(error) => {
                    diagnostics.push(format!(
                        "读取 Mod 文件信息失败 {}: {}",
                        path.display(),
                        error
                    ));
                    continue;
                }
            };

            let base = lower.trim_end_matches(".disabled").trim_end_matches(".jar").trim_end_matches(".zip");
            let mod_key = base
                .split(|c: char| c.is_ascii_digit())
                .next()
                .unwrap_or(base)
                .trim_end_matches('-')
                .trim_end_matches('_')
                .trim_end_matches('.');
            let first_seg = base
                .split('-')
                .next()
                .unwrap_or(base)
                .split('_')
                .next()
                .unwrap_or(base);

            let cn_name = find_cn_name(&modcn_index, mod_key, first_seg, base);

            mods.push(ModInfo {
                file_name: fname,
                file_identity,
                cn_name,
                enabled,
                size_kb,
                icon_url: String::new(),
                icon_urls: Vec::new(),
            });
        }
    }
    if let Some(warning) = recovery.source_warning {
        diagnostics.insert(0, warning);
    }
    let warning = (!diagnostics.is_empty()).then(|| diagnostics.join("\n"));
    if let Some(message) = &warning {
        eprintln!("[mod] Mod 列表存在读取错误: {}", message);
    }
    mods.sort_by(|a, b| a.file_name.to_lowercase().cmp(&b.file_name.to_lowercase()));
    Ok((mods_dir, mods, warning))
}

fn read_mod_icon_url(path: &Path) -> Option<String> {
    let mut archive = crate::mod_analyzer::open_mod_archive_for_icon(path).ok()?;
    let icon_path = find_mod_icon_path(&mut archive)?;
    let icon_path = normalize_icon_path(&icon_path)?;
    let mime = icon_mime_type(&icon_path)?;
    let icon_file = archive.by_name(&icon_path).ok()?;
    if icon_file.size() > MAX_MOD_ICON_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(icon_file.size() as usize);
    // ZIP 声明大小不可信，读取本身必须限量，避免校验之前耗尽内存。
    icon_file
        .take(MAX_MOD_ICON_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_MOD_ICON_BYTES {
        return None;
    }
    Some(format!("data:{};base64,{}", mime, base64_encode(&bytes)))
}

fn build_icon_patch(file_name: &str, urls: Vec<String>) -> Option<ModIconPatch> {
    let icon_urls = unique_icon_urls(urls);
    let icon_url = icon_urls.first()?.clone();
    Some(ModIconPatch {
        file_name: file_name.to_string(),
        icon_url,
        icon_urls,
    })
}

fn load_mod_icon_sources(
    game_dir: &str,
    name: &str,
) -> Result<HashMap<String, ModIconSource>, String> {
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let Some(data) = crate::mod_update::read_mod_update_cache_data(&game_root, &safe_name)? else {
        return Ok(HashMap::new());
    };
    let cache: ModIconCache =
        serde_json::from_str(&data).map_err(|error| format!("解析 Mod 图标缓存失败: {}", error))?;
    let mut out = HashMap::new();
    for file in cache.files.into_values() {
        let source = ModIconSource {
            sha1: file.sha1,
            modrinth_project_id: file
                .modrinth_project_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            curseforge_project_id: file.curseforge_project_id,
        };
        if source.sha1.is_empty()
            || (source.modrinth_project_id.is_none() && source.curseforge_project_id.is_none())
        {
            continue;
        }
        let rel = file.rel.replace('\\', "/");
        if !rel.is_empty() {
            out.insert(rel, source.clone());
        }
        if !file.file_name.is_empty() {
            out.insert(format!("mods/{}", file.file_name), source);
        }
    }
    Ok(out)
}

fn icon_source_for_file(
    sources: &HashMap<String, ModIconSource>,
    path: &Path,
) -> Option<ModIconSource> {
    let file_name = path.file_name()?.to_str()?;
    let rel = format!("mods/{}", file_name);
    let other_rel = match strip_disabled_suffix(&rel) {
        Some(enabled) => enabled.to_string(),
        None => format!("{}.disabled", rel),
    };
    let mut candidates = [sources.get(&rel), sources.get(&other_rel)]
        .into_iter()
        .flatten()
        .peekable();
    candidates.peek()?;
    crate::downloader::fs::ensure_managed_path_safe(path).ok()?;
    let sha1 = crate::downloader::fs::hash_file_sha1(path).ok()?;
    candidates
        .find(|source| source.sha1.eq_ignore_ascii_case(&sha1))
        .cloned()
}

fn lookup_online_mod_icon_urls(requests: &[OnlineIconRequest]) -> HashMap<String, Vec<String>> {
    if requests.is_empty() {
        return HashMap::new();
    }
    let http = match reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(10))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) oaoi-launcher/1.0")
        .build()
    {
        Ok(http) => http,
        Err(_) => return HashMap::new(),
    };

    let modrinth_ids = requests
        .iter()
        .filter_map(|item| item.source.modrinth_project_id.clone())
        .collect::<HashSet<_>>();
    let curseforge_ids = requests
        .iter()
        .filter_map(|item| item.source.curseforge_project_id)
        .collect::<HashSet<_>>();
    let mr_icons = lookup_modrinth_project_icons(&http, &modrinth_ids);
    let cf_icons = lookup_curseforge_project_icons(&http, &curseforge_ids);

    let mut out = HashMap::new();
    for item in requests {
        let mut urls = Vec::new();
        if let Some(project_id) = item.source.modrinth_project_id.as_deref() {
            if let Some(icon) = mr_icons.get(project_id) {
                urls.push(icon.clone());
            }
        }
        if let Some(project_id) = item.source.curseforge_project_id {
            if let Some(icons) = cf_icons.get(&project_id) {
                urls.extend(icons.clone());
            }
        }
        let urls = unique_icon_urls(urls);
        if !urls.is_empty() {
            out.insert(item.file_name.clone(), urls);
        }
    }
    out
}

fn lookup_modrinth_project_icons(
    http: &reqwest::blocking::Client,
    ids: &HashSet<String>,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let ids = ids.iter().cloned().collect::<Vec<_>>();
    for chunk in ids.chunks(100) {
        let Ok(ids_json) = serde_json::to_string(chunk) else {
            continue;
        };
        let url = format!(
            "{}?ids={}",
            MODRINTH_PROJECTS_API,
            urlencoding::encode(&ids_json)
        );
        let Ok(resp) = http.get(url).send() else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(json) = resp.json::<JsonValue>() else {
            continue;
        };
        let Some(items) = json.as_array() else {
            continue;
        };
        for item in items {
            let Some(id) = item["id"].as_str() else {
                continue;
            };
            let Some(icon_url) = item["icon_url"].as_str().and_then(non_empty_string) else {
                continue;
            };
            out.insert(id.to_string(), icon_url);
        }
    }
    out
}

fn lookup_curseforge_project_icons(
    http: &reqwest::blocking::Client,
    ids: &HashSet<u32>,
) -> HashMap<u32, Vec<String>> {
    let mut out = HashMap::new();
    let ids = ids.iter().copied().collect::<Vec<_>>();
    for chunk in ids.chunks(100) {
        let body = serde_json::json!({ "modIds": chunk, "filterPcOnly": true });
        let Ok(resp) = http
            .post(CURSEFORGE_MODS_API)
            .header("Accept", "application/json")
            .json(&body)
            .send()
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(json) = resp.json::<JsonValue>() else {
            continue;
        };
        let Some(items) = json["data"].as_array() else {
            continue;
        };
        for item in items {
            let Some(id) = item["id"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
            else {
                continue;
            };
            let mut urls = Vec::new();
            if let Some(url) = item["logo"]["thumbnailUrl"]
                .as_str()
                .and_then(non_empty_string)
            {
                push_curseforge_icon_urls(&mut urls, &url);
            }
            if let Some(url) = item["logo"]["url"].as_str().and_then(non_empty_string) {
                push_curseforge_icon_urls(&mut urls, &url);
            }
            let urls = unique_icon_urls(urls);
            if !urls.is_empty() {
                out.insert(id, urls);
            }
        }
    }
    out
}

fn push_curseforge_icon_urls(out: &mut Vec<String>, url: &str) {
    let Some(path) = forgecdn_path(url) else {
        out.push(url.to_string());
        return;
    };
    for host in [
        "media.forgecdn.net",
        "edge.forgecdn.net",
        "mediafilez.forgecdn.net",
    ] {
        out.push(format!("https://{}{}", host, path));
    }
}

fn forgecdn_path(url: &str) -> Option<&str> {
    for host in [
        "https://media.forgecdn.net",
        "https://edge.forgecdn.net",
        "https://mediafilez.forgecdn.net",
        "http://media.forgecdn.net",
        "http://edge.forgecdn.net",
        "http://mediafilez.forgecdn.net",
    ] {
        if let Some(path) = url.strip_prefix(host) {
            return Some(path);
        }
    }
    None
}

fn unique_icon_urls(urls: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for url in urls {
        let trimmed = url.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }
        out.push(trimmed.to_string());
    }
    out
}

fn find_mod_icon_path(archive: &mut ZipArchive<File>) -> Option<String> {
    if let Some(text) = read_zip_text(archive, "fabric.mod.json") {
        if let Ok(value) = serde_json::from_str::<JsonValue>(&text) {
            if let Some(path) = extract_icon_value(value.get("icon")) {
                return Some(path);
            }
        }
    }
    if let Some(text) = read_zip_text(archive, "quilt.mod.json") {
        if let Ok(value) = serde_json::from_str::<JsonValue>(&text) {
            if let Some(path) = extract_icon_value(value.pointer("/quilt_loader/metadata/icon"))
                .or_else(|| extract_icon_value(value.pointer("/metadata/icon")))
            {
                return Some(path);
            }
        }
    }
    // NeoForge 使用独立描述文件；保留既有格式优先级，并复用相同的 logoFile 解析。
    for descriptor in ["META-INF/mods.toml", "META-INF/neoforge.mods.toml"] {
        if let Some(text) = read_zip_text(archive, descriptor) {
            if let Ok(value) = toml::from_str::<toml::Value>(&text) {
                if let Some(path) = extract_forge_icon(&value) {
                    return Some(path);
                }
            }
        }
    }
    if let Some(text) = read_zip_text(archive, "mcmod.info") {
        if let Ok(value) = serde_json::from_str::<JsonValue>(&text) {
            if let Some(path) = extract_mcmod_icon(&value) {
                return Some(path);
            }
        }
    }
    None
}

fn read_zip_text(archive: &mut ZipArchive<File>, name: &str) -> Option<String> {
    let file = archive.by_name(name).ok()?;
    if file.size() > MAX_MOD_METADATA_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_MOD_METADATA_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= MAX_MOD_METADATA_BYTES).then_some(text)
}

fn extract_icon_value(value: Option<&JsonValue>) -> Option<String> {
    match value? {
        JsonValue::String(path) => non_empty_string(path),
        JsonValue::Object(map) => {
            let mut sized = map
                .iter()
                .filter_map(|(key, value)| {
                    let size = key.parse::<u32>().ok()?;
                    let path = value.as_str()?;
                    Some((size, path.to_string()))
                })
                .collect::<Vec<_>>();
            sized.sort_by_key(|(size, _)| *size);
            sized.pop().map(|(_, path)| path).or_else(|| {
                map.values()
                    .find_map(|value| value.as_str().map(str::to_string))
            })
        }
        _ => None,
    }
}

fn extract_forge_icon(value: &toml::Value) -> Option<String> {
    if let Some(path) = value.get("logoFile").and_then(|value| value.as_str()) {
        return non_empty_string(path);
    }
    value
        .get("mods")
        .and_then(|value| value.as_array())
        .and_then(|mods| {
            mods.iter().find_map(|item| {
                item.get("logoFile")
                    .and_then(|value| value.as_str())
                    .and_then(non_empty_string)
            })
        })
}

fn extract_mcmod_icon(value: &JsonValue) -> Option<String> {
    if let Some(items) = value.as_array() {
        return items.iter().find_map(extract_mcmod_icon_from_object);
    }
    if let Some(path) = extract_mcmod_icon_from_object(value) {
        return Some(path);
    }
    value
        .get("modList")
        .and_then(|value| value.as_array())
        .and_then(|items| items.iter().find_map(extract_mcmod_icon_from_object))
}

fn extract_mcmod_icon_from_object(value: &JsonValue) -> Option<String> {
    value
        .get("logoFile")
        .or_else(|| value.get("logo"))
        .and_then(|value| value.as_str())
        .and_then(non_empty_string)
}

fn non_empty_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn normalize_icon_path(path: &str) -> Option<String> {
    let normalized = path.trim().trim_start_matches('/').replace('\\', "/");
    if normalized.is_empty()
        || normalized.contains("..")
        || normalized.starts_with('/')
        || normalized.starts_with('\\')
    {
        None
    } else {
        Some(normalized)
    }
}

fn icon_mime_type(path: &str) -> Option<&'static str> {
    let lower = path.to_lowercase();
    if lower.ends_with(".png") {
        Some("image/png")
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if lower.ends_with(".gif") {
        Some("image/gif")
    } else if lower.ends_with(".webp") {
        Some("image/webp")
    } else if lower.ends_with(".svg") {
        Some("image/svg+xml")
    } else {
        None
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut index = 0;
    while index < bytes.len() {
        let b0 = bytes[index];
        let b1 = bytes.get(index + 1).copied().unwrap_or(0);
        let b2 = bytes.get(index + 2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0b0000_0011) << 4) | (b1 >> 4)) as usize] as char);
        if index + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0b0000_1111) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if index + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0b0011_1111) as usize] as char);
        } else {
            out.push('=');
        }
        index += 3;
    }
    out
}

struct ModCnIndex {
    exact: HashMap<String, String>,
    slugs: Vec<(String, String)>,
}

fn modcn_index() -> &'static ModCnIndex {
    static MODCN_INDEX: OnceLock<ModCnIndex> = OnceLock::new();
    MODCN_INDEX.get_or_init(|| build_modcn_index(load_modcn()))
}

fn build_modcn_index(entries: &[crate::modcn::ModCnEntry]) -> ModCnIndex {
    let mut exact = HashMap::new();
    let mut slugs = Vec::new();
    for entry in entries {
        if entry.cn_name.is_empty() || !contains_chinese(&entry.cn_name) {
            continue;
        }
        let en_lower = entry.en_name.to_lowercase();
        if !en_lower.is_empty() {
            let en_slug = en_lower.replace(' ', "-").replace('_', "-");
            if en_slug.len() >= 2 {
                exact
                    .entry(en_slug.clone())
                    .or_insert_with(|| entry.cn_name.clone());
                slugs.push((en_slug, entry.cn_name.clone()));
            }
        }
        let abbr_lower = entry.abbr.to_lowercase();
        if abbr_lower.len() >= 2 {
            exact
                .entry(abbr_lower)
                .or_insert_with(|| entry.cn_name.clone());
        }
    }
    ModCnIndex { exact, slugs }
}

fn find_cn_name(index: &ModCnIndex, mod_key: &str, first_seg: &str, base: &str) -> String {
    if mod_key.len() >= 2 {
        if let Some(name) = index.exact.get(mod_key) {
            return name.clone();
        }
    }
    // 按最长项目名前缀判断。同样长时采用词库中靠前的匹配。
    let slug_base = base.replace('_', "-");
    if let Some((_, name)) = index
        .slugs
        .iter()
        .rev()
        .filter(|(slug, _)| {
            slug_base == *slug
                || slug_base
                    .strip_prefix(slug.as_str())
                    .is_some_and(|rest| rest.starts_with(['-', '.']))
        })
        .max_by_key(|(slug, _)| slug.len())
    {
        return name.clone();
    }
    index.exact.get(first_seg).cloned().unwrap_or_default()
}

#[tauri::command]
pub async fn toggle_mod(
    game_dir: String,
    name: String,
    file_name: String,
    expected_instance_identity: String,
    expected_file_identity: String,
) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || {
        toggle_mod_blocking(
            &game_dir, &name, &file_name, &expected_instance_identity, &expected_file_identity,
        )
    })
        .await
        .map_err(|error| format!("切换 Mod 任务失败: {}", error))?
}

fn toggle_mod_blocking(
    game_dir: &str,
    name: &str,
    file_name: &str,
    expected_instance_identity: &str,
    expected_file_identity: &str,
) -> Result<bool, String> {
    let mutation_lock = mod_mutation_lock(game_dir, name)?;
    // 下载持锁时立即提示，避免用户操作在长任务结束后意外生效。
    let _mutation_guard = mutation_lock.try_lock().map_err(|error| match error {
        LockError::Busy => {
            "当前实例正在处理 Mod 文件，请完成或取消任务后重试".to_string()
        }
        LockError::Failed(message) => message,
    })?;
    let dir = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    require_list_instance(game_dir, &safe_name, expected_instance_identity)?;
    ensure_instance_not_running(game_dir, &safe_name)?;
    let safe_file_name = safe_path_name(file_name, "文件名")?;
    let mods_dir = version_dir(&dir, &safe_name).join("mods");
    let _file_task = crate::instance::begin_file_task()?;
    if crate::mod_update::recover_uncommitted_mod_update_transaction_in_file_task(
        &dir, &safe_name, &mods_dir,
    )? {
        // 恢复后同名文件也可能已换版本，旧列表发出的操作必须重新确认。
        return Err("已恢复中断的 Mod 文件事务，请刷新列表后重试".to_string());
    }
    let src = mods_dir.join(&safe_file_name);
    // 校验和重命名使用同一文件句柄，避免移动同名替代文件。
    let file = crate::mod_update::open_mod_to_rename(&src)?;
    if crate::mod_update::opened_regular_file_token(&src, &file)? != expected_file_identity {
        return Err("Mod 文件已变化，请刷新列表后重试".to_string());
    }
    let disabled_base = strip_disabled_suffix(&safe_file_name);
    let archive_name = disabled_base.unwrap_or(&safe_file_name);
    let supported = crate::mod_analyzer::is_mod_archive_name(archive_name, false)
        || (crate::mod_analyzer::is_zip_archive_name(archive_name)
            && crate::mod_analyzer::instance_accepts_legacy_forge_zip(&dir, &safe_name)
            && crate::mod_analyzer::is_opened_legacy_forge_zip_mod(&file)?);
    if !supported {
        return Err("不支持的文件类型".to_string());
    }
    let (dst_name, new_enabled) = if let Some(base) = disabled_base {
        (base.to_string(), true)
    } else {
        (format!("{}.disabled", safe_file_name), false)
    };
    let dst = mods_dir.join(&dst_name);
    crate::downloader::fs::ensure_managed_path_safe(&dst)?;
    // 同名启用版和禁用版可能同时存在，不能让 rename 覆盖任意一份。
    match std::fs::symlink_metadata(&dst) {
        Ok(_) => return Err(format!("目标路径已存在，已拒绝覆盖: {}", dst_name)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("检查目标路径失败: {}", error)),
    }
    require_list_instance(game_dir, &safe_name, expected_instance_identity)?;
    crate::mod_update::move_opened_mod_to_vacant_path(&src, &file, &dst)
        .map_err(|e| format!("重命名失败: {}", e))?;
    Ok(new_enabled)
}

fn strip_disabled_suffix(file_name: &str) -> Option<&str> {
    const SUFFIX: &str = ".disabled";
    let split_at = file_name.len().checked_sub(SUFFIX.len())?;
    // 普通中文文件名的字节位置可能不在字符边界上。
    let base = file_name.get(..split_at)?;
    let suffix = file_name.get(split_at..)?;
    if suffix.eq_ignore_ascii_case(SUFFIX) && !base.is_empty() {
        Some(base)
    } else {
        None
    }
}

#[tauri::command]
pub async fn delete_mod(
    game_dir: String,
    name: String,
    file_name: String,
    expected_instance_identity: String,
    expected_file_identity: String,
) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || {
        delete_mod_blocking(
            &game_dir, &name, &file_name, &expected_instance_identity, &expected_file_identity,
        )
    })
        .await
        .map_err(|error| format!("删除 Mod 任务失败: {}", error))?
}

fn delete_mod_blocking(
    game_dir: &str,
    name: &str,
    file_name: &str,
    expected_instance_identity: &str,
    expected_file_identity: &str,
) -> Result<bool, String> {
    let mutation_lock = mod_mutation_lock(game_dir, name)?;
    let _mutation_guard = mutation_lock.try_lock().map_err(|error| match error {
        LockError::Busy => {
            "当前实例正在处理 Mod 文件，请完成或取消任务后重试".to_string()
        }
        LockError::Failed(message) => message,
    })?;
    let dir = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    require_list_instance(game_dir, &safe_name, expected_instance_identity)?;
    ensure_instance_not_running(game_dir, &safe_name)?;
    let safe_file_name = safe_path_name(file_name, "文件名")?;
    let mods_dir = version_dir(&dir, &safe_name).join("mods");
    let _file_task = crate::instance::begin_file_task()?;
    if crate::mod_update::recover_uncommitted_mod_update_transaction_in_file_task(
        &dir, &safe_name, &mods_dir,
    )? {
        return Err("已恢复中断的 Mod 文件事务，请刷新列表后重试".to_string());
    }
    let target = mods_dir.join(&safe_file_name);
    require_list_instance(game_dir, &safe_name, expected_instance_identity)?;
    crate::mod_update::remove_regular_file_with_token(&target, expected_file_identity)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{collect_mod_infos, mod_mutation_lock, strip_disabled_suffix};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    fn instance_token(game_dir: &str, name: &str) -> String {
        let path = super::version_dir(&super::resolve_game_dir(game_dir), name);
        crate::mod_update::instance_directory_token(&path).ok().flatten().unwrap_or_default()
    }

    fn file_token(game_dir: &str, name: &str, file_name: &str) -> String {
        let path = super::version_dir(&super::resolve_game_dir(game_dir), name)
            .join("mods")
            .join(file_name);
        crate::mod_update::regular_file_token(&path).ok().flatten().unwrap_or_default()
    }

    fn list_mods_blocking(game_dir: &str, name: &str) -> Result<Vec<super::ModInfo>, String> {
        super::list_mods_blocking(game_dir, name, &instance_token(game_dir, name))
            .map(|view| view.mods)
    }

    fn toggle_mod(game_dir: String, name: String, file_name: String) -> Result<bool, String> {
        super::toggle_mod_blocking(
            &game_dir, &name, &file_name, &instance_token(&game_dir, &name),
            &file_token(&game_dir, &name, &file_name),
        )
    }

    fn delete_mod(game_dir: String, name: String, file_name: String) -> Result<bool, String> {
        super::delete_mod_blocking(
            &game_dir, &name, &file_name, &instance_token(&game_dir, &name),
            &file_token(&game_dir, &name, &file_name),
        )
    }

    struct ModIconFixture(std::path::PathBuf);

    impl ModIconFixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "oaoi-mod-icon-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn jar(&self, entries: &[(&str, &str)]) -> std::path::PathBuf {
            use std::io::Write;
            let path = self.0.join("图标测试.jar");
            let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            for (name, contents) in entries {
                archive
                    .start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                archive.write_all(contents.as_bytes()).unwrap();
            }
            archive.finish().unwrap();
            path
        }
    }

    impl Drop for ModIconFixture {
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
                .starts_with("oaoi-mod-icon-"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    fn falsify_icon_entry_size(path: &std::path::Path, name: &str) {
        let mut bytes = std::fs::read(path).unwrap();
        let central = (0..bytes.len().saturating_sub(46))
            .find(|&index| {
                bytes.get(index..index + 4) == Some(b"PK\x01\x02")
                    && bytes.get(index + 46..index + 46 + name.len()) == Some(name.as_bytes())
            })
            .unwrap();
        let local =
            u32::from_le_bytes(bytes[central + 42..central + 46].try_into().unwrap()) as usize;
        // 保留真实压缩内容和 CRC，仅把两个目录头的声明大小改小。
        bytes[local + 22..local + 26].copy_from_slice(&4u32.to_le_bytes());
        bytes[central + 24..central + 28].copy_from_slice(&4u32.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn mod图标和描述文件按实际解压长度拒绝伪造声明() {
        let fixture = ModIconFixture::new();
        let descriptor = r#"{"icon":"logo.png"}"#;
        for length in [super::MAX_MOD_ICON_BYTES, super::MAX_MOD_ICON_BYTES + 1] {
            let icon = "x".repeat(length as usize);
            let path = fixture.jar(&[("fabric.mod.json", descriptor), ("logo.png", &icon)]);
            falsify_icon_entry_size(&path, "logo.png");
            assert_eq!(
                super::read_mod_icon_url(&path).is_some(),
                length <= super::MAX_MOD_ICON_BYTES
            );
        }
        for length in [
            super::MAX_MOD_METADATA_BYTES,
            super::MAX_MOD_METADATA_BYTES + 1,
        ] {
            let padded = format!(
                "{descriptor}{}",
                " ".repeat(length as usize - descriptor.len())
            );
            let path = fixture.jar(&[("fabric.mod.json", &padded), ("logo.png", "icon")]);
            falsify_icon_entry_size(&path, "fabric.mod.json");
            assert_eq!(
                super::read_mod_icon_url(&path).is_some(),
                length <= super::MAX_MOD_METADATA_BYTES
            );
        }
    }

    #[test]
    fn forge和neoforge描述文件均能读取内置图标() {
        let fixture = ModIconFixture::new();
        let icon = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#;
        let expected = format!(
            "data:image/svg+xml;base64,{}",
            super::base64_encode(icon.as_bytes())
        );
        for descriptor in ["META-INF/mods.toml", "META-INF/neoforge.mods.toml"] {
            for metadata in [
                "logoFile = 'logo.svg'",
                "[[mods]]\nmodId = 'example'\nlogoFile = 'logo.svg'",
            ] {
                let path = fixture.jar(&[(descriptor, metadata), ("logo.svg", icon)]);
                assert_eq!(
                    super::read_mod_icon_url(&path).as_deref(),
                    Some(expected.as_str())
                );
            }
        }
    }

    #[test]
    fn neoforge图标保持既有格式优先级并允许异常描述回退() {
        let fixture = ModIconFixture::new();
        for (descriptor, metadata) in [
            ("fabric.mod.json", r#"{"icon":"existing.png"}"#),
            (
                "quilt.mod.json",
                r#"{"quilt_loader":{"metadata":{"icon":"existing.png"}}}"#,
            ),
            ("META-INF/mods.toml", "logoFile = 'existing.png'"),
        ] {
            let path = fixture.jar(&[
                (descriptor, metadata),
                ("META-INF/neoforge.mods.toml", "logoFile = 'neoforge.png'"),
            ]);
            let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
            assert_eq!(
                super::find_mod_icon_path(&mut archive).as_deref(),
                Some("existing.png")
            );
        }
        for metadata in ["invalid = [", "[[mods]]\nmodId = 'without_icon'"] {
            let path = fixture.jar(&[
                ("META-INF/mods.toml", metadata),
                ("META-INF/neoforge.mods.toml", "logoFile = 'neoforge.png'"),
            ]);
            let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
            assert_eq!(
                super::find_mod_icon_path(&mut archive).as_deref(),
                Some("neoforge.png")
            );
            drop(archive);

            let path = fixture.jar(&[
                ("META-INF/neoforge.mods.toml", metadata),
                ("mcmod.info", r#"[{"logoFile":"legacy.png"}]"#),
            ]);
            let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
            assert_eq!(
                super::find_mod_icon_path(&mut archive).as_deref(),
                Some("legacy.png")
            );
        }
    }

    struct InterruptedRollbackFixture {
        root: std::path::PathBuf,
        game_root: std::path::PathBuf,
        mods: std::path::PathBuf,
        journal: std::path::PathBuf,
        new_name: String,
    }

    impl InterruptedRollbackFixture {
        fn new(same_name: bool) -> Self {
            let root = std::env::temp_dir().join(format!(
                "oaoi-mod-entry-recovery-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            let game_root = root.join(".minecraft");
            let mods = crate::instance::version_dir(&game_root, "恢复实例").join("mods");
            let journal = game_root
                .join("launcher-data/mod-update-rollback")
                .join("恢复实例.json");
            let fixture = Self {
                root,
                game_root,
                mods,
                journal,
                new_name: if same_name {
                    "旧模组.jar"
                } else {
                    "新模组.jar"
                }
                .into(),
            };
            std::fs::create_dir_all(&fixture.mods).unwrap();
            std::fs::create_dir_all(fixture.journal.parent().unwrap()).unwrap();
            std::fs::write(fixture.mods.join("旧模组.jar"), b"old").unwrap();
            std::fs::write(fixture.mods.join("新版备份.jar.oaoi-old"), b"new").unwrap();
            let old_hash =
                crate::downloader::fs::hash_file_sha1(&fixture.mods.join("旧模组.jar")).unwrap();
            let new_hash =
                crate::downloader::fs::hash_file_sha1(&fixture.mods.join("新版备份.jar.oaoi-old"))
                    .unwrap();
            let journal = serde_json::json!({
                "version": 10,
                "instanceIdentity": crate::mod_update::instance_directory_identity(fixture.mods.parent().unwrap()).unwrap(),
                "activeManualRollback": { "moves": [
                    {"fromFileName": fixture.new_name, "toFileName": "新版备份.jar.oaoi-old", "sha1": new_hash},
                    {"fromFileName": "旧模组.jar.oaoi-old", "toFileName": "旧模组.jar", "sha1": old_hash}
                ] }
            });
            std::fs::write(&fixture.journal, serde_json::to_vec(&journal).unwrap()).unwrap();
            fixture
        }

        fn game_dir(&self) -> String {
            self.game_root.to_string_lossy().into_owned()
        }

        fn assert_recovered(&self) {
            assert_eq!(
                std::fs::read(self.mods.join(&self.new_name)).unwrap(),
                b"new"
            );
            assert_eq!(
                std::fs::read(self.mods.join("旧模组.jar.oaoi-old")).unwrap(),
                b"old"
            );
            assert!(!self.mods.join("新版备份.jar.oaoi-old").exists());
            let journal: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&self.journal).unwrap()).unwrap();
            assert!(journal["activeManualRollback"].is_null());
        }
    }

    impl Drop for InterruptedRollbackFixture {
        fn drop(&mut self) {
            if let Ok(root) = self.root.canonicalize() {
                if root.parent() == std::env::temp_dir().canonicalize().ok().as_deref() {
                    let _ = std::fs::remove_dir_all(root);
                }
            }
        }
    }

    #[test]
    fn 重建后旧实例标识与被换掉的文件标识都不能再操作() {
        let fixture = ModIconFixture::new();
        let game_dir = fixture.0.to_str().unwrap();
        let name = "同名实例";
        let instance = super::version_dir(&super::resolve_game_dir(game_dir), name);
        let file_name = "shared.jar";
        let file = instance.join("mods").join(file_name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"same").unwrap();
        let old_instance = instance_token(game_dir, name);
        let list = super::list_mods_blocking(game_dir, name, &old_instance).unwrap();
        let old_file = &list.mods[0].file_identity;
        std::fs::rename(&file, file.with_extension("prev")).unwrap();
        std::fs::write(&file, b"same").unwrap();

        for error in [
            super::toggle_mod_blocking(game_dir, name, file_name, &old_instance, old_file),
            super::delete_mod_blocking(game_dir, name, file_name, &old_instance, old_file),
        ] {
            assert!(error.unwrap_err().contains("Mod 文件已变化"));
        }
        std::fs::rename(&instance, instance.with_file_name("已移出实例")).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"new instance").unwrap();
        let error = super::delete_mod_blocking(
            game_dir, name, file_name, &old_instance, &file_token(game_dir, name, file_name),
        ).unwrap_err();
        assert!(error.contains("实例目录已变化"));
        assert_eq!(std::fs::read(file).unwrap(), b"new instance");
    }

    #[test]
    fn 普通及流式列表扫描先恢复中断回档() {
        for stream_scan in [false, true] {
            let fixture = InterruptedRollbackFixture::new(false);
            let mods = if stream_scan {
                let lock = mod_mutation_lock(&fixture.game_dir(), "恢复实例").unwrap();
                let _guard = lock.lock().unwrap();
                collect_mod_infos(&fixture.game_dir(), "恢复实例")
                    .unwrap()
                    .1
            } else {
                list_mods_blocking(&fixture.game_dir(), "恢复实例").unwrap()
            };
            assert_eq!(mods.len(), 1);
            assert_eq!(mods[0].file_name, fixture.new_name);
            fixture.assert_recovered();
        }
    }

    #[test]
    fn 启停和删除先恢复回档且拒绝旧列表操作() {
        for same_name in [false, true] {
            for delete in [false, true] {
                let fixture = InterruptedRollbackFixture::new(same_name);
                let result = if delete {
                    delete_mod(
                        fixture.game_dir(),
                        "恢复实例".into(),
                        "旧模组.jar".into(),
                    )
                } else {
                    toggle_mod(fixture.game_dir(), "恢复实例".into(), "旧模组.jar".into())
                };
                assert!(result.unwrap_err().contains("请刷新列表后重试"));
                fixture.assert_recovered();
                if delete {
                    assert!(delete_mod(
                        fixture.game_dir(),
                        "恢复实例".into(),
                        fixture.new_name.clone()
                    )
                    .unwrap());
                    assert!(!fixture.mods.join(&fixture.new_name).exists());
                } else {
                    assert!(!toggle_mod(
                        fixture.game_dir(),
                        "恢复实例".into(),
                        fixture.new_name.clone()
                    )
                    .unwrap());
                    assert_eq!(
                        std::fs::read(fixture.mods.join(format!("{}.disabled", fixture.new_name)))
                            .unwrap(),
                        b"new"
                    );
                }
                assert_eq!(
                    std::fs::read(fixture.mods.join("旧模组.jar.oaoi-old")).unwrap(),
                    b"old"
                );
            }
        }
    }

    #[test]
    fn 回档恢复冲突时列表启停删除均保留文件和日志() {
        for action in ["list", "toggle", "delete"] {
            let fixture = InterruptedRollbackFixture::new(true);
            std::fs::write(fixture.mods.join("旧模组.jar"), b"user-changed").unwrap();
            let journal_before = std::fs::read(&fixture.journal).unwrap();
            let error = match action {
                "list" => list_mods_blocking(&fixture.game_dir(), "恢复实例")
                    .err()
                    .unwrap(),
                "toggle" => toggle_mod(fixture.game_dir(), "恢复实例".into(), "旧模组.jar".into())
                    .unwrap_err(),
                _ => delete_mod(
                    fixture.game_dir(),
                    "恢复实例".into(),
                    "旧模组.jar".into(),
                )
                .unwrap_err(),
            };
            assert!(error.contains("回档文件已变化或发生冲突"));
            assert_eq!(
                std::fs::read(fixture.mods.join("旧模组.jar")).unwrap(),
                b"user-changed"
            );
            assert_eq!(
                std::fs::read(fixture.mods.join("新版备份.jar.oaoi-old")).unwrap(),
                b"new"
            );
            assert_eq!(std::fs::read(&fixture.journal).unwrap(), journal_before);
            assert!(!fixture.mods.join("旧模组.jar.disabled").exists());
        }
    }

    #[test]
    fn 下载持锁时启停和删除立即返回忙碌() {
        let dir = std::env::temp_dir().join(format!("oaoi-mod-busy-{}", std::process::id()));
        let game_dir = dir.to_string_lossy().to_string();
        let lock = mod_mutation_lock(&game_dir, "busy").unwrap();
        let guard = lock.lock().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let toggle = toggle_mod(game_dir.clone(), "busy".into(), "test.jar".into());
            let delete = delete_mod(game_dir, "busy".into(), "test.jar".into());
            tx.send((toggle, delete)).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(guard);
        worker.join().unwrap();
        let (toggle, delete) = result.expect("同步操作不应等待下载释放事务锁");
        assert!(toggle.unwrap_err().contains("正在处理 Mod"));
        assert!(delete.unwrap_err().contains("正在处理 Mod"));
    }

    #[test]
    fn 同一实例复用同一把_mod_事务锁() {
        let game_dir = std::env::temp_dir().join("oaoi-mod-lock-test");
        let game_dir = game_dir.to_string_lossy();
        let first = mod_mutation_lock(&game_dir, "测试实例").unwrap();
        let second = mod_mutation_lock(&game_dir, "测试实例").unwrap();
        let other = mod_mutation_lock(&game_dir, "另一个实例").unwrap();

        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other));
    }

    #[cfg(windows)]
    #[test]
    fn 同一游戏目录的盘符与实际_unc_共用_mod_事务锁() {
        use crate::windows_paths::test_support::{LongPathDirectory, unc_alias};
        let fixture = LongPathDirectory::with_minimum_length("mod-unc-lock", 0);
        let Some(unc) = unc_alias(&fixture.path) else { return };
        let local = mod_mutation_lock(fixture.path.to_str().unwrap(), "测试实例").unwrap();
        let remote = mod_mutation_lock(unc.to_str().unwrap(), "测试实例").unwrap();
        let guard = local.lock().unwrap();
        assert!(matches!(remote.try_lock(), Err(crate::transaction_lock::LockError::Busy)));
        drop(guard);
        let guard = remote.lock().unwrap();
        assert!(matches!(local.try_lock(), Err(crate::transaction_lock::LockError::Busy)));
        drop(guard);
        eprintln!("已验证盘符与实际 UNC 共用实例锁");
    }

    #[cfg(windows)]
    #[test]
    fn windows_mod_事务锁区分独立目录并保持创建前后身份() {
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let root = self.0.canonicalize().unwrap();
                let temp = std::env::temp_dir().canonicalize().unwrap();
                assert_eq!(root.parent(), Some(temp.as_path()));
                assert!(root
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("oaoi_mod_identity_"));
                std::fs::remove_dir_all(root).unwrap();
            }
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().canonicalize().unwrap().join(format!(
            "oaoi_mod_identity_{}_{}",
            std::process::id(),
            unique
        )));
        std::fs::create_dir(&fixture.0).unwrap();
        let game_root = fixture.0.join("new-game");
        let game_dir = game_root.to_string_lossy();
        let first = mod_mutation_lock(&game_dir, "K").unwrap();
        let second = mod_mutation_lock(&game_dir, "K").unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        let versions = game_root.join(".minecraft").join("versions");
        for name in ["K", "K", "Σ"] {
            std::fs::create_dir_all(versions.join(name)).unwrap();
        }
        assert_ne!(
            versions.join("K").canonicalize().unwrap(),
            versions.join("K").canonicalize().unwrap()
        );
        assert!(Arc::ptr_eq(
            &first,
            &mod_mutation_lock(&game_dir, "k").unwrap()
        ));
        assert!(Arc::ptr_eq(
            &second,
            &mod_mutation_lock(&game_dir, "K").unwrap()
        ));
        let first_guard = first.lock().unwrap();
        assert!(second.try_lock().is_ok());
        let greek = mod_mutation_lock(&game_dir, "Σ").unwrap();
        assert!(Arc::ptr_eq(
            &greek,
            &mod_mutation_lock(&game_dir, "σ").unwrap()
        ));
        let other_game = fixture.0.join("other");
        assert!(!Arc::ptr_eq(
            &first,
            &mod_mutation_lock(&other_game.to_string_lossy(), "K").unwrap()
        ));
        drop(first_guard);
    }

    #[test]
    fn 禁用后缀按大小写正确去除() {
        assert_eq!(
            strip_disabled_suffix("example.jar.disabled").unwrap(),
            "example.jar"
        );
        assert_eq!(
            strip_disabled_suffix("example.jar.DISABLED").unwrap(),
            "example.jar"
        );
        assert_eq!(
            strip_disabled_suffix("中文模组.jar.DiSaBlEd"),
            Some("中文模组.jar")
        );
        assert_eq!(strip_disabled_suffix("中文模组.jar"), None);
        assert_eq!(strip_disabled_suffix("example.jar"), None);
        assert_eq!(strip_disabled_suffix(".disabled"), None);
        assert_eq!(strip_disabled_suffix("a.jar"), None);
    }

    #[test]
    fn 全角空白名称的_mod_启停删除不影响另一文件或实例() {
        let fixture = ModIconFixture::new();
        let game_dir = fixture.0.to_string_lossy().to_string();
        let root = crate::instance::resolve_game_dir(&game_dir);
        for name in ["实例", "\u{3000}实例"] {
            let mods = crate::instance::version_dir(&root, name).join("mods");
            std::fs::create_dir_all(&mods).unwrap();
            std::fs::write(mods.join("a.jar"), b"plain").unwrap();
            std::fs::write(mods.join("\u{3000}a.jar"), name.as_bytes()).unwrap();
        }
        let selected = crate::instance::version_dir(&root, "\u{3000}实例").join("mods");
        let other = crate::instance::version_dir(&root, "实例").join("mods");
        assert!(!toggle_mod(
            game_dir.clone(),
            "\u{3000}实例".into(),
            "\u{3000}a.jar".into()
        )
        .unwrap());
        assert!(!selected.join("\u{3000}a.jar").exists());
        assert_eq!(
            std::fs::read(selected.join("\u{3000}a.jar.disabled")).unwrap(),
            "\u{3000}实例".as_bytes()
        );
        delete_mod(
            game_dir,
            "\u{3000}实例".into(),
            "\u{3000}a.jar.disabled".into(),
        )
        .unwrap();
        assert!(!selected.join("\u{3000}a.jar.disabled").exists());
        assert_eq!(std::fs::read(selected.join("a.jar")).unwrap(), b"plain");
        assert_eq!(std::fs::read(other.join("a.jar")).unwrap(), b"plain");
        assert_eq!(
            std::fs::read(other.join("\u{3000}a.jar")).unwrap(),
            "实例".as_bytes()
        );
    }

    #[test]
    fn 切换_mod_拒绝覆盖已存在的另一状态文件() {
        let root =
            std::env::temp_dir().join(format!("oaoi-mod-toggle-collision-{}", std::process::id()));
        let game_dir = root.to_string_lossy().to_string();
        let mods_dir =
            crate::instance::version_dir(&crate::instance::resolve_game_dir(&game_dir), "测试实例")
                .join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let enabled = mods_dir.join("中文模组.jar");
        let disabled = mods_dir.join("中文模组.jar.disabled");
        std::fs::write(&enabled, b"enabled-version").unwrap();
        std::fs::write(&disabled, b"disabled-version").unwrap();

        for file_name in ["中文模组.jar", "中文模组.jar.disabled"] {
            let error =
                toggle_mod(game_dir.clone(), "测试实例".into(), file_name.into()).unwrap_err();
            assert!(error.contains("目标路径已存在"));
            assert_eq!(std::fs::read(&enabled).unwrap(), b"enabled-version");
            assert_eq!(std::fs::read(&disabled).unwrap(), b"disabled-version");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 切换_mod_拒绝目标目录且允许正常双向切换() {
        let root =
            std::env::temp_dir().join(format!("oaoi-mod-toggle-directory-{}", std::process::id()));
        let game_dir = root.to_string_lossy().to_string();
        let mods_dir =
            crate::instance::version_dir(&crate::instance::resolve_game_dir(&game_dir), "测试实例")
                .join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let enabled = mods_dir.join("example.jar");
        let disabled = mods_dir.join("example.jar.disabled");
        std::fs::write(&enabled, b"mod-content").unwrap();
        std::fs::create_dir(&disabled).unwrap();

        let error =
            toggle_mod(game_dir.clone(), "测试实例".into(), "example.jar".into()).unwrap_err();
        assert!(error.contains("目标路径已存在"));
        assert_eq!(std::fs::read(&enabled).unwrap(), b"mod-content");
        assert!(disabled.is_dir());
        std::fs::remove_dir(&disabled).unwrap();

        assert!(!toggle_mod(game_dir.clone(), "测试实例".into(), "example.jar".into()).unwrap());
        assert!(!enabled.exists());
        assert_eq!(std::fs::read(&disabled).unwrap(), b"mod-content");
        assert!(toggle_mod(game_dir, "测试实例".into(), "example.jar.disabled".into()).unwrap());
        assert!(!disabled.exists());
        assert_eq!(std::fs::read(&enabled).unwrap(), b"mod-content");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 读取_mod_列表等待实例事务锁() {
        let fixture = ModIconFixture::new();
        let game_dir = fixture.0.to_string_lossy().into_owned();
        let instance = super::version_dir(&super::resolve_game_dir(&game_dir), "测试实例");
        std::fs::create_dir_all(&instance).unwrap();
        let identity = crate::mod_update::instance_directory_token(&instance)
            .unwrap()
            .unwrap();
        let lock = mod_mutation_lock(&game_dir, "测试实例").unwrap();
        let guard = lock.lock().unwrap();
        let (sender, receiver) = mpsc::channel();

        let worker = std::thread::spawn(move || {
            let result = super::list_mods_blocking(&game_dir, "测试实例", &identity);
            sender.send(result).unwrap();
        });

        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
        drop(guard);
        let result = receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert!(result.mods.is_empty());
        worker.join().unwrap();
    }

    #[test]
    fn 无法读取_mod_目录时返回诊断错误() {
        let root = std::env::temp_dir().join(format!("oaoi-mod-read-error-{}", std::process::id()));
        let mods = root
            .join(".minecraft")
            .join("versions")
            .join("测试实例")
            .join("mods");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(mods.parent().unwrap()).unwrap();
        std::fs::write(&mods, b"not a directory").unwrap();

        let error = match collect_mod_infos(root.to_string_lossy().as_ref(), "测试实例") {
            Err(error) => error,
            Ok(_) => panic!("无法读取 Mod 目录时不应返回成功"),
        };

        assert!(error.contains("读取 Mod 目录失败"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn windows目录联接不能列出启停或删除外部mod() {
        use std::os::windows::process::CommandExt;

        for redirected in ["versions", "instance", "mods"] {
            let root = std::env::temp_dir().join(format!(
                "oaoi-mod-junction-{}-{:032x}",
                redirected,
                rand::random::<u128>()
            ));
            let outside = root.join("outside");
            let game_dir = root.join("game").to_string_lossy().to_string();
            let game_root = crate::instance::resolve_game_dir(&game_dir);
            let instance = crate::instance::version_dir(&game_root, "测试实例");
            let (link, external_mods) = match redirected {
                "versions" => (
                    instance.parent().unwrap().to_path_buf(),
                    outside.join("测试实例").join("mods"),
                ),
                "instance" => (instance.clone(), outside.join("mods")),
                _ => (instance.join("mods"), outside.clone()),
            };
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&external_mods).unwrap();
            let external_file = external_mods.join("外部模组.jar");
            std::fs::write(&external_file, b"outside").unwrap();
            let output = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .creation_flags(0x08000000)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "创建测试目录联接失败: {:?}",
                output
            );

            assert!(list_mods_blocking(&game_dir, "测试实例").is_err());
            assert!(
                toggle_mod(game_dir.clone(), "测试实例".into(), "外部模组.jar".into()).is_err()
            );
            assert!(
                delete_mod(game_dir, "测试实例".into(), "外部模组.jar".into())
                    .is_err()
            );
            assert_eq!(std::fs::read(&external_file).unwrap(), b"outside");
            assert!(!external_mods.join("外部模组.jar.disabled").exists());

            std::fs::remove_dir(&link).unwrap();
            let resolved = root.canonicalize().unwrap();
            assert_eq!(
                resolved.parent(),
                Some(std::env::temp_dir().canonicalize().unwrap().as_path())
            );
            std::fs::remove_dir_all(resolved).unwrap();
        }
    }
}
