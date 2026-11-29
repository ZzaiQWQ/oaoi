use crate::downloader::event::DownloadEvent;
use crate::downloader::{
    DownloadCandidate, DownloadEngineOptions, DownloadManager, DownloadRequest,
};
use crate::instance::{
    cf_api_key, install_download_pool, is_cancelled, register_download_manager, safe_path_name,
    scoped_task_key, try_register_cancel_for_progress, unregister_cancel,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};


const MODRINTH_MIRROR_API: &str = "https://mod.mcimirror.top/modrinth/v2";
const MODRINTH_OFFICIAL_API: &str = "https://api.modrinth.com/v2";
const CURSEFORGE_MIRROR_API: &str = "https://mod.mcimirror.top/curseforge/v1";
const CURSEFORGE_OFFICIAL_API: &str = "https://api.curseforge.com/v1";
const MODPACK_VERSION_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_MODPACK_VERSION_CACHE_ENTRIES: usize = 64;
const BOTH_VERSION_SESSION_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_BOTH_VERSION_SESSIONS: usize = 64;
const BOTH_VERSION_STREAM_PAGE_SIZE: usize = 50;
const MAX_CF_VERSION_PAGES_PER_QUERY: usize = 3;
const BOTH_VERSION_FILTER_ALL: &str = "all";
const BOTH_PROJECT_ID_SEPARATOR: &str = "@@cf@@";
const MODPACK_ARCHIVE_CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MODPACK_ARCHIVE_CACHE_BYTES: u64 = crate::modpack::MAX_MODPACK_TOTAL_SIZE;

#[derive(Clone)]
struct CachedModrinthVersions {
    fetched_at: Instant,
    history: Arc<ModrinthVersionHistory>,
}

struct ModrinthVersionHistory {
    versions: Vec<ModpackVersionInfo>,
    source_total: usize,
}

impl ModrinthVersionHistory {
    fn platform_page(&self, offset: u32, page_size: usize) -> FetchedVersionPage {
        let start = (offset as usize).min(self.source_total);
        let end = start.saturating_add(page_size).min(self.source_total);
        // 平台游标保留被过滤条目占用的位置，会话只复制本页需要的版本。
        let first = self.versions.partition_point(|version| version.source_order < start as u64);
        let last = self.versions.partition_point(|version| version.source_order < end as u64);
        FetchedVersionPage {
            versions: self.versions[first..last].to_vec(),
            source_count: end - start,
            total: Some(u32::try_from(self.source_total).unwrap_or(u32::MAX)),
            cf_page_digest: None,
        }
    }
}

struct CachedBothVersionSession {
    last_accessed: Instant,
    session: Arc<Mutex<BothVersionSession>>,
}

#[derive(Default)]
struct BothVersionSession {
    snapshot: CombinedVersionSnapshot,
    modrinth: VersionSourceState,
    curseforge: VersionSourceState,
    modrinth_versions: Arc<OnceLock<Result<Arc<ModrinthVersionHistory>, String>>>,
    curseforge_official: Arc<OnceLock<bool>>,
}

#[derive(Default)]
struct VersionSourceState {
    cursor: u32,
    buffer: VecDeque<ModpackVersionInfo>,
    total: Option<u32>,
    exhausted: bool,
    failed: bool,
    successful: bool,
    error: Option<String>,
    cf_seen_pages: HashSet<[u8; 32]>,
}

#[derive(Default)]
struct CombinedVersionSnapshot {
    versions: Vec<ModpackVersionInfo>,
    platform_ids: HashMap<String, usize>,
    cross_keys: HashMap<String, Vec<usize>>,
    updated_rows: BTreeSet<usize>,
}

struct FetchedVersionPage {
    versions: Vec<ModpackVersionInfo>,
    source_count: usize,
    total: Option<u32>,
    cf_page_digest: Option<[u8; 32]>,
}

struct FetchedVersionArray {
    values: Vec<serde_json::Value>,
    total: Option<u32>,
    official_curseforge: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ArchiveDownloadMetadata {
    expected_size: Option<u64>,
    expected_sha1: Option<String>,
}

fn modrinth_version_cache() -> &'static Mutex<HashMap<String, CachedModrinthVersions>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedModrinthVersions>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn both_version_session_cache() -> &'static Mutex<HashMap<String, CachedBothVersionSession>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedBothVersionSession>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(serde::Serialize, Clone)]
pub struct ModpackResult {
    pub title: String,
    pub description: String,
    pub author: String,
    pub downloads: u64,
    pub icon_url: String,
    pub icon_urls: Vec<String>,
    pub mr_url: String,
    pub cf_url: String,
    pub project_id: String,
    pub mr_project_id: String,
    pub cf_project_id: String,
    pub slug: String,
    pub source: String, // "modrinth"、"curseforge" 或 "both"
}

#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum ModpackSearchResponse {
    Projects(Vec<ModpackResult>),
    Page(ModpackSearchPage),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ProjectSearchEndpoint {
    Mirror,
    Official,
}

#[derive(Clone, Copy, Default, serde::Deserialize, serde::Serialize)]
pub struct ModpackSearchCursor {
    modrinth: Option<u32>,
    curseforge: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modrinth_endpoint: Option<ProjectSearchEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    curseforge_endpoint: Option<ProjectSearchEndpoint>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModpackSearchPage {
    projects: Vec<ModpackResult>,
    has_more: bool,
    source_errors: Vec<ModpackVersionSourceError>,
    next_cursor: ModpackSearchCursor,
}

struct ProjectSourcePage {
    projects: Vec<ModpackResult>,
    total: Option<u32>,
}

type FetchedProjectPage = Result<(ProjectSourcePage, ProjectSearchEndpoint), String>;

const MODPACK_PROJECT_PAGE_SIZE: usize = 20;

#[tauri::command]
pub async fn search_modpacks(
    query: String,
    offset: Option<u32>,
    cursor: Option<ModpackSearchCursor>,
    include_page_info: Option<bool>,
) -> Result<ModpackSearchResponse, String> {
    let offset = Some(offset.unwrap_or(0));
    let cursor = cursor.unwrap_or(ModpackSearchCursor {
        modrinth: offset,
        curseforge: offset,
        ..ModpackSearchCursor::default()
    });
    tokio::task::spawn_blocking(move || {
        let page = do_search_modpacks(&query, cursor)?;
        Ok(if include_page_info.unwrap_or(false) {
            ModpackSearchResponse::Page(page)
        } else {
            ModpackSearchResponse::Projects(page.projects)
        })
    })
    .await
    .map_err(|e| format!("线程错误: {}", e))?
}

fn do_search_modpacks(
    query: &str,
    cursor: ModpackSearchCursor,
) -> Result<ModpackSearchPage, String> {
    let http = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|e| e.to_string())?;

    let (mr_result, cf_result) = std::thread::scope(|s| {
        let mr_handle = s.spawn(|| {
            cursor
                .modrinth
                .map(|offset| search_mr_modpacks(&http, query, offset, cursor.modrinth_endpoint))
        });
        let cf_handle = s.spawn(|| {
            cursor
                .curseforge
                .map(|offset| search_cf_modpacks(&http, query, offset, cursor.curseforge_endpoint))
        });

        (
            mr_handle
                .join()
                .unwrap_or_else(|_| Some(Err("Modrinth 搜索线程异常退出".to_string()))),
            cf_handle
                .join()
                .unwrap_or_else(|_| Some(Err("CurseForge 搜索线程异常退出".to_string()))),
        )
    });
    describe_project_search_page(cursor, mr_result, cf_result)
}

fn collect_platform_project_results(
    mr_results: Vec<ModpackResult>,
    cf_results: Vec<ModpackResult>,
) -> Vec<ModpackResult> {
    let mut seen = HashSet::new();
    // 搜索响应只提供各平台自己的项目 ID，重复的显示名不能证明项目归属相同。
    mr_results
        .into_iter()
        .chain(cf_results)
        .filter(|item| {
            let id = item.project_id.trim();
            !id.is_empty() && id != "0" && seen.insert((item.source.clone(), id.to_owned()))
        })
        .collect()
}

fn split_combined_project_id(project_id: &str) -> (&str, Option<&str>) {
    match project_id.split_once(BOTH_PROJECT_ID_SEPARATOR) {
        Some((modrinth_id, curseforge_id))
            if !modrinth_id.is_empty() && !curseforge_id.is_empty() =>
        {
            (modrinth_id, Some(curseforge_id))
        }
        _ => (project_id, None),
    }
}

fn describe_project_search_page(
    cursor: ModpackSearchCursor,
    mr_result: Option<FetchedProjectPage>,
    cf_result: Option<FetchedProjectPage>,
) -> Result<ModpackSearchPage, String> {
    let any_successful = [&mr_result, &cf_result]
        .iter()
        .any(|result| result.as_ref().is_some_and(Result::is_ok));
    let mut source_errors = Vec::new();
    let mut has_more = false;
    let mut consume = |source, offset, result| match (offset, result) {
        (Some(offset), Some(Ok((page, endpoint)))) => {
            let ProjectSourcePage { projects, total } = page;
            let end = u32::saturating_add(offset, projects.len() as u32);
            // 两个平台各自按消费的条目推进，合并后的行数不代表平台分页状态。
            let more = end > offset
                && total.map_or(projects.len() >= MODPACK_PROJECT_PAGE_SIZE, |total| {
                    end < total
                });
            has_more |= more;
            (projects, more.then_some(end), more.then_some(endpoint))
        }
        (Some(_), Some(Err(message))) => {
            source_errors.push(ModpackVersionSourceError { source, message });
            (Vec::new(), None, None)
        }
        _ => (Vec::new(), None, None),
    };
    let (mr, modrinth, modrinth_endpoint) = consume("modrinth", cursor.modrinth, mr_result);
    let (cf, curseforge, curseforge_endpoint) = consume("curseforge", cursor.curseforge, cf_result);
    if !any_successful && !source_errors.is_empty() {
        let messages = source_errors
            .iter()
            .map(|error| format!("{}: {}", error.source, error.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!("整合包搜索失败: {}", messages));
    }

    let mut projects = collect_platform_project_results(mr, cf);
    projects.sort_by(|a, b| b.downloads.cmp(&a.downloads));
    Ok(ModpackSearchPage {
        projects,
        has_more,
        source_errors,
        next_cursor: ModpackSearchCursor {
            modrinth,
            curseforge,
            modrinth_endpoint,
            curseforge_endpoint,
        },
    })
}

fn search_mr_modpacks(
    http: &reqwest::blocking::Client,
    query: &str,
    offset: u32,
    pinned: Option<ProjectSearchEndpoint>,
) -> FetchedProjectPage {
    fetch_project_page(pinned, |endpoint| {
        let base = match endpoint {
            ProjectSearchEndpoint::Mirror => MODRINTH_MIRROR_API,
            ProjectSearchEndpoint::Official => MODRINTH_OFFICIAL_API,
        };
        fetch_mr_modpack_search(http, &build_mr_modpack_search_url(base, query, offset))
    })
}

fn build_mr_modpack_search_url(base: &str, query: &str, offset: u32) -> String {
    if query.is_empty() {
        format!(
            "{}/search?facets=[[\"project_type:modpack\"]]&limit=20&offset={}&index=downloads",
            base, offset
        )
    } else {
        format!(
            "{}/search?query={}&facets=[[\"project_type:modpack\"]]&limit=20&offset={}&index=relevance",
            base,
            urlencoding::encode(query),
            offset
        )
    }
}

fn fetch_mr_modpack_search(
    http: &reqwest::blocking::Client,
    url: &str,
) -> Result<ProjectSourcePage, String> {
    let resp = http.get(url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let json: serde_json::Value = resp.json().map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    {
        let hits = json["hits"]
            .as_array()
            .ok_or_else(|| "Modrinth 搜索结果缺少 hits 数组".to_string())?;
        for hit in hits {
            let slug = hit["slug"].as_str().unwrap_or("").to_string();
            let icon_urls =
                unique_icon_urls(vec![hit["icon_url"].as_str().unwrap_or("").to_string()]);
            results.push(ModpackResult {
                title: hit["title"].as_str().unwrap_or("").to_string(),
                description: hit["description"].as_str().unwrap_or("").to_string(),
                author: hit["author"].as_str().unwrap_or("").to_string(),
                downloads: hit["downloads"].as_u64().unwrap_or(0),
                icon_url: icon_urls.first().cloned().unwrap_or_default(),
                icon_urls,
                mr_url: format!("https://modrinth.com/modpack/{}", slug),
                cf_url: String::new(),
                project_id: hit["project_id"].as_str().unwrap_or("").to_string(),
                mr_project_id: hit["project_id"].as_str().unwrap_or("").to_string(),
                cf_project_id: String::new(),
                slug,
                source: "modrinth".to_string(),
            });
        }
    }
    Ok(ProjectSourcePage {
        projects: results,
        total: json["total_hits"]
            .as_u64()
            .and_then(|total| u32::try_from(total).ok()),
    })
}

fn search_cf_modpacks(
    http: &reqwest::blocking::Client,
    query: &str,
    offset: u32,
    pinned: Option<ProjectSearchEndpoint>,
) -> FetchedProjectPage {
    fetch_project_page(pinned, |endpoint| {
        let official = endpoint == ProjectSearchEndpoint::Official;
        let base = if official {
            CURSEFORGE_OFFICIAL_API
        } else {
            CURSEFORGE_MIRROR_API
        };
        fetch_cf_modpack_search(
            http,
            &build_cf_modpack_search_url(base, query, offset),
            official,
            offset,
        )
    })
}

fn fetch_project_page(
    pinned: Option<ProjectSearchEndpoint>,
    mut fetch: impl FnMut(ProjectSearchEndpoint) -> Result<ProjectSourcePage, String>,
) -> FetchedProjectPage {
    // 偏移属于首次返回数据的端点，后续页出错时只报告该端点的错误。
    if let Some(endpoint) = pinned {
        return fetch(endpoint).map(|page| (page, endpoint));
    }
    let endpoints = [
        ProjectSearchEndpoint::Mirror,
        ProjectSearchEndpoint::Official,
    ];
    let mut last_err = None;
    for endpoint in endpoints {
        match fetch(endpoint) {
            Ok(page)
                if !page.projects.is_empty() || endpoint == ProjectSearchEndpoint::Official =>
            {
                return Ok((page, endpoint));
            }
            Ok(_) => {}
            Err(err) => last_err = Some(err),
        }
    }

    Err(last_err.unwrap_or_else(|| "整合包搜索无结果".to_string()))
}

fn build_cf_modpack_search_url(base: &str, query: &str, offset: u32) -> String {
    let sort_field = if query.is_empty() { "6" } else { "1" };
    format!(
        "{}/mods/search?gameId=432&classId=4471&searchFilter={}&pageSize=20&sortField={}&sortOrder=desc&index={}",
        base,
        urlencoding::encode(query),
        sort_field,
        offset,
    )
}

fn fetch_cf_modpack_search(
    http: &reqwest::blocking::Client,
    url: &str,
    official: bool,
    offset: u32,
) -> Result<ProjectSourcePage, String> {
    let mut req = http.get(url).header("Accept", "application/json");
    if official {
        req = req.header("x-api-key", &cf_api_key());
    }
    let resp = req.send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let json: serde_json::Value = resp.json().map_err(|e| e.to_string())?;
    verify_curseforge_page_offset(&json, offset)?;

    let mut results = Vec::new();
    {
        let data = json["data"]
            .as_array()
            .ok_or_else(|| "CurseForge 搜索结果缺少 data 数组".to_string())?;
        for item in data {
            let authors = item["authors"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|a| a["name"].as_str())
                .unwrap_or("");
            let mut icon_urls = Vec::new();
            if let Some(url) = item["logo"]["thumbnailUrl"].as_str() {
                push_curseforge_icon_urls(&mut icon_urls, url);
            }
            if let Some(url) = item["logo"]["url"].as_str() {
                push_curseforge_icon_urls(&mut icon_urls, url);
            }
            let icon_urls = unique_icon_urls(icon_urls);
            let id = item["id"].as_u64().unwrap_or(0);
            let fallback_url = format!("https://www.curseforge.com/minecraft/modpacks/{}", id);
            let cf_url = item["links"]["websiteUrl"]
                .as_str()
                .unwrap_or(&fallback_url);
            results.push(ModpackResult {
                title: item["name"].as_str().unwrap_or("").to_string(),
                description: item["summary"].as_str().unwrap_or("").to_string(),
                author: authors.to_string(),
                downloads: item["downloadCount"].as_u64().unwrap_or(0),
                icon_url: icon_urls.first().cloned().unwrap_or_default(),
                icon_urls,
                mr_url: String::new(),
                cf_url: cf_url.to_string(),
                project_id: id.to_string(),
                mr_project_id: String::new(),
                cf_project_id: id.to_string(),
                slug: item["slug"].as_str().unwrap_or("").to_string(),
                source: "curseforge".to_string(),
            });
        }
    }
    Ok(ProjectSourcePage {
        projects: results,
        total: json["pagination"]["totalCount"]
            .as_u64()
            .and_then(|total| u32::try_from(total).ok()),
    })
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


const MODPACK_VERSION_PAGE_SIZE: usize = 20;

#[derive(serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct ModpackVersionArtifact {
    pub source: String,
    pub version_id: String,
    pub download_url: String,
    pub download_urls: Vec<String>,
    pub file_name: String,
    pub file_size: u64,
    pub sha1: String,
}

#[derive(serde::Serialize, Clone)]
pub struct ModpackVersionInfo {
    pub version_name: String,
    pub mc_versions: String,
    pub download_url: String,
    pub download_urls: Vec<String>,
    pub file_name: String,
    pub file_size: u64,
    pub sha1: String,
    pub date: String,
    pub version_id: String,
    pub artifact_source: String,
    pub artifacts: Vec<ModpackVersionArtifact>,
    #[serde(skip)]
    published_at: String,
    #[serde(skip)]
    source_rank: u8,
    #[serde(skip)]
    source_order: u64,
    #[serde(skip)]
    platform_mask: u8,
    #[serde(skip)]
    platform_ids: Vec<String>,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum ModpackVersionResponse {
    Versions(Vec<ModpackVersionInfo>),
    Page(ModpackVersionPage),
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModpackVersionPage {
    versions: Vec<ModpackVersionInfo>,
    updated_versions: Vec<ModpackVersionPatch>,
    source_errors: Vec<ModpackVersionSourceError>,
    has_more: bool,
    reset_required: bool,
    next_offset: u32,
}

impl ModpackVersionPage {
    fn reset_required() -> Self {
        Self {
            versions: Vec::new(),
            updated_versions: Vec::new(),
            source_errors: Vec::new(),
            has_more: false,
            reset_required: true,
            next_offset: 0,
        }
    }
}

#[derive(serde::Serialize)]
struct ModpackVersionPatch {
    offset: usize,
    version: ModpackVersionInfo,
}

#[derive(serde::Serialize)]
struct ModpackVersionSourceError {
    source: &'static str,
    message: String,
}

#[tauri::command]
pub async fn get_modpack_versions(
    project_id: String,
    source: String,
    offset: Option<u32>,
    query_session_id: Option<String>,
    include_page_info: Option<bool>,
) -> Result<ModpackVersionResponse, String> {
    let offset = offset.unwrap_or(0);
    if query_session_id
        .as_ref()
        .is_some_and(|id| id.is_empty() || id.len() > 128 || id.contains('\0'))
    {
        return Err("无效的整合包版本查询会话".to_string());
    }
    let include_page_info = include_page_info.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        let page = do_get_modpack_versions(
            &project_id,
            &source,
            offset,
            query_session_id.as_deref(),
            include_page_info,
        )?;
        if include_page_info {
            Ok(ModpackVersionResponse::Page(page))
        } else {
            Ok(ModpackVersionResponse::Versions(page.versions))
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

fn do_get_modpack_versions(
    project_id: &str,
    source: &str,
    offset: u32,
    query_session_id: Option<&str>,
    require_session: bool,
) -> Result<ModpackVersionPage, String> {
    let http = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|e| e.to_string())?;

    match source {
        "both" => {
            get_both_modpack_versions(&http, project_id, offset, query_session_id, require_session)
        }
        "curseforge" => {
            get_cf_modpack_versions(&http, project_id, offset, query_session_id, require_session)
        }
        _ => get_mr_modpack_versions(&http, project_id, offset, query_session_id, require_session),
    }
}

fn get_both_modpack_versions(
    http: &reqwest::blocking::Client,
    project_id: &str,
    offset: u32,
    query_session_id: Option<&str>,
    require_session: bool,
) -> Result<ModpackVersionPage, String> {
    let (modrinth_id, curseforge_id) = split_combined_project_id(project_id);
    let Some(curseforge_id) = curseforge_id else {
        return get_mr_modpack_versions(
            http,
            modrinth_id,
            offset,
            query_session_id,
            require_session,
        );
    };

    let cache_key = version_session_key(
        both_version_session_key(modrinth_id, curseforge_id, BOTH_VERSION_FILTER_ALL),
        query_session_id,
    );
    let Some(session) = get_version_session(&cache_key, !require_session || offset == 0) else {
        return Ok(ModpackVersionPage::reset_required());
    };
    let mut session_guard = session
        .lock()
        .map_err(|_| "整合包版本查询会话锁已损坏".to_string())?;
    let target = (offset as usize).saturating_add(MODPACK_VERSION_PAGE_SIZE);
    let modrinth_versions = Arc::clone(&session_guard.modrinth_versions);
    let curseforge_official = Arc::clone(&session_guard.curseforge_official);
    let result = ensure_both_version_session(
        &mut session_guard,
        target,
        BOTH_VERSION_STREAM_PAGE_SIZE,
        |cursor, page_size| {
            // 本次分页固定使用首次获取的版本列表。
            let versions = modrinth_versions
                .get_or_init(|| get_cached_or_fetch_modrinth_versions(http, modrinth_id))
                .as_ref()
                .map_err(Clone::clone)?;
            Ok(versions.platform_page(cursor, page_size))
        },
        |cursor, page_size| {
            get_cf_modpack_version_page(http, curseforge_id, cursor, page_size, &curseforge_official)
        },
    );
    if restart_curseforge_version_session(curseforge_id, &curseforge_official, result.is_err()) {
        drop(session_guard);
        remove_both_version_session(&cache_key, &session);
        if offset == 0 {
            return get_both_modpack_versions(http, project_id, offset, query_session_id, require_session);
        }
        return Ok(ModpackVersionPage::reset_required());
    }
    if let Err(error) = result {
        if !session_guard.curseforge.has_more() {
            drop(session_guard);
            remove_both_version_session(&cache_key, &session);
        }
        return Err(error);
    }
    Ok(describe_version_session_page(
        &session_guard,
        offset,
        session_guard.modrinth.has_more() || session_guard.curseforge.has_more(),
    ))
}

fn both_version_session_key(modrinth_id: &str, curseforge_id: &str, filter: &str) -> String {
    format!(
        "both\0{}\0{}\0{}",
        modrinth_id.trim(),
        curseforge_id.trim(),
        filter.trim()
    )
}

fn version_session_key(mut key: String, query_session_id: Option<&str>) -> String {
    if let Some(id) = query_session_id {
        key.push('\0');
        key.push_str(id);
    }
    key
}

fn get_version_session(cache_key: &str, create: bool) -> Option<Arc<Mutex<BothVersionSession>>> {
    let mut cache = both_version_session_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    get_version_session_in(&mut cache, cache_key, Instant::now(), create)
}

fn get_version_session_in(
    cache: &mut HashMap<String, CachedBothVersionSession>,
    cache_key: &str,
    now: Instant,
    create: bool,
) -> Option<Arc<Mutex<BothVersionSession>>> {
    cache.retain(|_, entry| {
        now.saturating_duration_since(entry.last_accessed) < BOTH_VERSION_SESSION_TTL
    });
    if let Some(entry) = cache.get_mut(cache_key) {
        entry.last_accessed = now;
        return Some(entry.session.clone());
    }
    if !create {
        return None;
    }

    if cache.len() >= MAX_BOTH_VERSION_SESSIONS {
        if let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_accessed)
            .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest_key);
        }
    }

    let session = Arc::new(Mutex::new(BothVersionSession::default()));
    cache.insert(
        cache_key.to_string(),
        CachedBothVersionSession {
            last_accessed: now,
            session: session.clone(),
        },
    );
    Some(session)
}

fn remove_both_version_session(cache_key: &str, session: &Arc<Mutex<BothVersionSession>>) {
    let mut cache = both_version_session_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let should_remove = cache
        .get(cache_key)
        .is_some_and(|entry| Arc::ptr_eq(&entry.session, session));
    if should_remove {
        cache.remove(cache_key);
    }
}

fn ensure_both_version_session<FM, FC>(
    session: &mut BothVersionSession,
    target: usize,
    page_size: usize,
    fetch_mr: FM,
    fetch_cf: FC,
) -> Result<(), String>
where
    FM: Fn(u32, usize) -> Result<FetchedVersionPage, String> + Sync,
    FC: Fn(u32, usize) -> Result<FetchedVersionPage, String> + Sync,
{
    let mut cf_pages_left = MAX_CF_VERSION_PAGES_PER_QUERY;
    while session.snapshot.versions.len() < target {
        if !refill_version_sources(session, page_size, &fetch_mr, &fetch_cf, &mut cf_pages_left)? {
            break;
        }
        let Some((candidate, identity_keys)) = pop_next_version_candidate(session) else {
            break;
        };
        session.snapshot.push_frozen(candidate, identity_keys);
    }

    if session.snapshot.versions.is_empty()
        && session.modrinth.buffer.is_empty()
        && session.curseforge.buffer.is_empty()
        && !session.modrinth.successful
        && !session.curseforge.successful
    {
        let errors = [
            session.modrinth.error.as_deref(),
            session.curseforge.error.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        return Err(format!("获取整合包版本失败: {}", errors.join("; ")));
    }
    Ok(())
}

fn both_version_session_page(session: &BothVersionSession, offset: u32) -> Vec<ModpackVersionInfo> {
    let start = (offset as usize).min(session.snapshot.versions.len());
    let end = start
        .saturating_add(MODPACK_VERSION_PAGE_SIZE)
        .min(session.snapshot.versions.len());
    session.snapshot.versions[start..end].to_vec()
}

fn describe_version_session_page(
    session: &BothVersionSession,
    offset: u32,
    sources_have_more: bool,
) -> ModpackVersionPage {
    let start = offset as usize;
    let versions = both_version_session_page(session, offset);
    let has_more =
        sources_have_more || start.saturating_add(versions.len()) < session.snapshot.versions.len();
    // 已返回的行保持原索引，后到的制品随分页结果补发。
    let updated_versions = session
        .snapshot
        .updated_rows
        .range(..start)
        .map(|&offset| ModpackVersionPatch {
            offset,
            version: session.snapshot.versions[offset].clone(),
        })
        .collect();
    let source_errors = [
        ("modrinth", &session.modrinth),
        ("curseforge", &session.curseforge),
    ]
    .into_iter()
    .filter_map(|(source, state)| {
        state
            .error
            .as_ref()
            .map(|message| ModpackVersionSourceError {
                source,
                message: message.clone(),
            })
    })
    .collect();
    ModpackVersionPage {
        next_offset: offset.saturating_add(versions.len() as u32),
        versions,
        updated_versions,
        source_errors,
        has_more,
        reset_required: false,
    }
}

impl VersionSourceState {
    fn has_more(&self) -> bool {
        !self.buffer.is_empty() || (!self.exhausted && !self.failed)
    }
}

fn refill_version_sources<FM, FC>(
    session: &mut BothVersionSession,
    page_size: usize,
    fetch_mr: &FM,
    fetch_cf: &FC,
    cf_pages_left: &mut usize,
) -> Result<bool, String>
where
    FM: Fn(u32, usize) -> Result<FetchedVersionPage, String> + Sync,
    FC: Fn(u32, usize) -> Result<FetchedVersionPage, String> + Sync,
{
    loop {
        let need_mr = session.modrinth.buffer.is_empty()
            && !session.modrinth.exhausted
            && !session.modrinth.failed;
        let need_cf = session.curseforge.buffer.is_empty()
            && !session.curseforge.exhausted
            && !session.curseforge.failed;
        if !need_mr && !need_cf {
            return Ok(true);
        }
        if need_cf {
            if *cf_pages_left == 0 {
                // 本轮页数耗尽时等待下一轮，保持跨来源排序。
                return Ok(false);
            }
            *cf_pages_left -= 1;
        }

        let mr_cursor = session.modrinth.cursor;
        let cf_cursor = session.curseforge.cursor;
        let (mr_result, cf_result) = if need_mr && need_cf {
            std::thread::scope(|scope| {
                let mr_handle = scope.spawn(|| fetch_mr(mr_cursor, page_size));
                let cf_handle = scope.spawn(|| fetch_cf(cf_cursor, page_size));
                (
                    Some(
                        mr_handle
                            .join()
                            .unwrap_or_else(|_| Err("Modrinth 版本线程异常退出".to_string())),
                    ),
                    Some(
                        cf_handle
                            .join()
                            .unwrap_or_else(|_| Err("CurseForge 版本线程异常退出".to_string())),
                    ),
                )
            })
        } else if need_mr {
            (Some(fetch_mr(mr_cursor, page_size)), None)
        } else {
            (None, Some(fetch_cf(cf_cursor, page_size)))
        };

        if let Some(result) = mr_result {
            apply_source_page(&mut session.modrinth, "mr", "Modrinth", page_size, result);
        }
        if let Some(result) = cf_result {
            if let Ok(page) = &result {
                require_consistent_cf_page(&mut session.curseforge, page, page_size)?;
            }
            apply_source_page(
                &mut session.curseforge,
                "cf",
                "CurseForge",
                page_size,
                result,
            );
        }
    }
}

fn require_consistent_cf_page(
    state: &mut VersionSourceState,
    page: &FetchedVersionPage,
    page_size: usize,
) -> Result<(), String> {
    if page.source_count > page_size || state.cursor.checked_add(page.source_count as u32).is_none() {
        return Err("CurseForge 版本页超出请求范围，请重试本页".to_string());
    }
    if page.source_count == 0 && page.total.or(state.total).is_some_and(|total| total > state.cursor) {
        return Err("CurseForge 版本页为空，但仍有未读取的记录，请重试本页".to_string());
    }
    // 无偏移字段的镜像仍需检测重复原始页。
    if page.cf_page_digest.is_some_and(|digest| !state.cf_seen_pages.insert(digest)) {
        return Err("CurseForge 重复返回了已读取的版本页，请重试本页".to_string());
    }
    Ok(())
}

fn version_source_exhausted(state: &VersionSourceState, count: usize, requested: usize) -> bool {
    count == 0
        || state
            .total
            .map_or(count < requested, |total| state.cursor >= total)
}

fn apply_source_page(
    state: &mut VersionSourceState,
    source: &str,
    label: &str,
    requested: usize,
    result: Result<FetchedVersionPage, String>,
) {
    match result {
        Ok(page) => {
            state.successful = true;
            state.total = page.total.or(state.total);
            state.cursor = state.cursor.saturating_add(page.source_count as u32);
            enqueue_source_versions(state, page.versions, source);
            state.exhausted = version_source_exhausted(state, page.source_count, requested);
        }
        Err(error) => {
            state.failed = true;
            state.error = Some(format!("{label}: {error}"));
            eprintln!("[modpack-versions] 当前查询会话冻结失败源: {label}: {error}");
        }
    }
}

fn enqueue_source_versions(
    state: &mut VersionSourceState,
    versions: Vec<ModpackVersionInfo>,
    source: &str,
) {
    let mut versions = versions
        .into_iter()
        .map(|version| prepare_platform_version(version, source))
        .collect::<Vec<_>>();
    versions.sort_by(compare_version_order);
    state.buffer.extend(versions);
}

fn compare_version_order(
    left: &ModpackVersionInfo,
    right: &ModpackVersionInfo,
) -> std::cmp::Ordering {
    right
        .published_at
        .cmp(&left.published_at)
        .then_with(|| left.source_rank.cmp(&right.source_rank))
        .then_with(|| left.source_order.cmp(&right.source_order))
        .then_with(|| left.version_id.cmp(&right.version_id))
}

fn pop_next_version_candidate(
    session: &mut BothVersionSession,
) -> Option<(ModpackVersionInfo, Vec<String>)> {
    let choose_mr = match (
        session.modrinth.buffer.front(),
        session.curseforge.buffer.front(),
    ) {
        (Some(mr), Some(cf)) => compare_version_order(mr, cf) != std::cmp::Ordering::Greater,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => return None,
    };
    let mut candidate = if choose_mr {
        session.modrinth.buffer.pop_front()?
    } else {
        session.curseforge.buffer.pop_front()?
    };
    let mut identity_keys = cross_platform_version_identity_keys(&candidate);
    let known_ids = &session.snapshot.platform_ids;
    let counterpart = if candidate
        .platform_ids
        .iter()
        .any(|id| known_ids.contains_key(id))
    {
        None
    } else if choose_mr {
        remove_unique_cross_match(&candidate, &mut session.curseforge.buffer, known_ids)
    } else {
        remove_unique_cross_match(&candidate, &mut session.modrinth.buffer, known_ids)
    };
    if let Some(counterpart) = counterpart {
        identity_keys.extend(cross_platform_version_identity_keys(&counterpart));
        merge_modpack_version_display(&mut candidate, counterpart);
    }
    identity_keys.sort();
    identity_keys.dedup();
    Some((candidate, identity_keys))
}

fn remove_unique_cross_match(
    candidate: &ModpackVersionInfo,
    buffer: &mut VecDeque<ModpackVersionInfo>,
    known_ids: &HashMap<String, usize>,
) -> Option<ModpackVersionInfo> {
    let keys = cross_platform_version_identity_keys(candidate)
        .into_iter()
        .collect::<HashSet<_>>();
    if keys.is_empty() {
        return None;
    }
    let matches = buffer
        .iter()
        .enumerate()
        .filter_map(|(index, version)| {
            if version.platform_mask & candidate.platform_mask != 0
                || version
                    .platform_ids
                    .iter()
                    .any(|id| known_ids.contains_key(id))
            {
                return None;
            }
            cross_platform_version_identity_keys(version)
                .into_iter()
                .any(|key| keys.contains(&key))
                .then_some(index)
        })
        .collect::<Vec<_>>();
    if matches.len() == 1 {
        buffer.remove(matches[0])
    } else {
        None
    }
}

#[cfg(test)]
fn merge_cross_platform_versions(
    mr_versions: Vec<ModpackVersionInfo>,
    cf_versions: Vec<ModpackVersionInfo>,
) -> Vec<ModpackVersionInfo> {
    let mut session = BothVersionSession::default();
    enqueue_source_versions(&mut session.modrinth, mr_versions, "mr");
    enqueue_source_versions(&mut session.curseforge, cf_versions, "cf");
    session.modrinth.exhausted = true;
    session.curseforge.exhausted = true;
    while let Some((candidate, identity_keys)) = pop_next_version_candidate(&mut session) {
        session.snapshot.push_frozen(candidate, identity_keys);
    }
    session.snapshot.versions
}

fn prepare_platform_version(mut version: ModpackVersionInfo, source: &str) -> ModpackVersionInfo {
    let artifact_source = if source == "mr" {
        "modrinth"
    } else {
        "curseforge"
    };
    version.source_rank = if source == "mr" { 0 } else { 1 };
    version.platform_mask = if source == "mr" { 1 } else { 2 };
    let original_id = version.version_id.trim();
    let scoped_id = if original_id.is_empty() {
        format!("{}:offset:{}", source, version.source_order)
    } else {
        format!("{}:{}", source, original_id)
    };
    version.version_id = scoped_id.clone();
    version.platform_ids = vec![scoped_id];
    version.artifact_source = artifact_source.to_string();
    if version.artifacts.is_empty() {
        version.artifacts.push(ModpackVersionArtifact {
            source: artifact_source.to_string(),
            version_id: version.version_id.clone(),
            download_url: version.download_url.clone(),
            download_urls: version.download_urls.clone(),
            file_name: version.file_name.clone(),
            file_size: version.file_size,
            sha1: version.sha1.clone(),
        });
    } else {
        for artifact in &mut version.artifacts {
            artifact.source = artifact_source.to_string();
            artifact.version_id = version.version_id.clone();
        }
    }
    version
}

impl CombinedVersionSnapshot {
    fn push_frozen(&mut self, candidate: ModpackVersionInfo, identity_keys: Vec<String>) -> bool {
        if candidate
            .platform_ids
            .iter()
            .any(|id| self.platform_ids.contains_key(id))
        {
            return false;
        }

        let mut matches = HashSet::new();
        for key in &identity_keys {
            if let Some(indices) = self.cross_keys.get(key) {
                for &index in indices {
                    if self.versions[index].platform_mask & candidate.platform_mask == 0 {
                        matches.insert(index);
                    }
                }
            }
        }

        if matches.len() == 1 {
            let index = *matches.iter().next().unwrap();
            let platform_ids = candidate.platform_ids.clone();
            // 旧行的主制品和排序保持不变，只追加匹配的平台制品。
            merge_modpack_version_artifacts(
                &mut self.versions[index],
                candidate.platform_mask,
                candidate.platform_ids,
                candidate.artifacts,
            );
            self.register(index, platform_ids, identity_keys);
            self.updated_rows.insert(index);
            return false;
        }

        let index = self.versions.len();
        let platform_ids = candidate.platform_ids.clone();
        self.versions.push(candidate);
        self.register(index, platform_ids, identity_keys);
        true
    }

    fn register(&mut self, index: usize, platform_ids: Vec<String>, identity_keys: Vec<String>) {
        for id in platform_ids {
            self.platform_ids.entry(id).or_insert(index);
        }
        for key in identity_keys {
            let indices = self.cross_keys.entry(key).or_default();
            if !indices.contains(&index) {
                indices.push(index);
            }
        }
    }
}

fn cross_platform_version_identity_keys(version: &ModpackVersionInfo) -> Vec<String> {
    let mut keys = Vec::new();
    let sha1 = version.sha1.trim().to_ascii_lowercase();
    if sha1.len() == 40 && sha1.chars().all(|ch| ch.is_ascii_hexdigit()) {
        keys.push(format!("sha1\0{}", sha1));
    }

    let version_name = normalize_version_identity_part(&version.version_name);
    let mc_versions = normalize_minecraft_version_list(&version.mc_versions);
    let artifact_stem = normalize_artifact_stem(&version.file_name);
    if !version_name.is_empty()
        && !mc_versions.is_empty()
        && !version.date.is_empty()
        && !artifact_stem.is_empty()
    {
        keys.push(format!(
            "release-file\0{}\0{}\0{}\0{}",
            version_name, mc_versions, version.date, artifact_stem
        ));
    }
    keys
}

fn normalize_version_identity_part(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn normalize_minecraft_version_list(value: &str) -> String {
    let mut versions = value
        .split(',')
        .map(|item| item.trim().to_lowercase())
        .filter(|item| {
            !item.is_empty()
                && !matches!(item.as_str(), "forge" | "fabric" | "quilt" | "neoforge")
                && !item.starts_with("java ")
        })
        .collect::<Vec<_>>();
    versions.sort();
    versions.dedup();
    versions.join(",")
}

fn normalize_artifact_stem(file_name: &str) -> String {
    let stem = std::path::Path::new(file_name.trim())
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let normalized = normalize_version_identity_part(stem);
    if matches!(normalized.as_str(), "modpack" | "pack") {
        String::new()
    } else {
        normalized
    }
}

fn merge_modpack_version_display(current: &mut ModpackVersionInfo, candidate: ModpackVersionInfo) {
    // 这里只合并 UI 身份，下载字段必须完整保留当前选中的单个平台制品。
    if candidate.source_rank < current.source_rank {
        // source=both 固定优先 MR，并一次替换整套制品字段，禁止跨格式拼接元数据。
        current.download_url = candidate.download_url.clone();
        current.download_urls = candidate.download_urls.clone();
        current.file_name = candidate.file_name.clone();
        current.file_size = candidate.file_size;
        current.sha1 = candidate.sha1.clone();
        current.version_id = candidate.version_id.clone();
        current.artifact_source = candidate.artifact_source.clone();
        current.source_rank = candidate.source_rank;
        current.source_order = candidate.source_order;
    }
    if current.version_name.is_empty() {
        current.version_name = candidate.version_name;
    }
    if current.mc_versions.is_empty() {
        current.mc_versions = candidate.mc_versions;
    }
    if current.date.is_empty() {
        current.date = candidate.date;
    }
    if current.published_at.is_empty() {
        current.published_at = candidate.published_at;
    }
    merge_modpack_version_artifacts(
        current,
        candidate.platform_mask,
        candidate.platform_ids,
        candidate.artifacts,
    );
}

fn merge_modpack_version_artifacts(
    current: &mut ModpackVersionInfo,
    platform_mask: u8,
    platform_ids: Vec<String>,
    artifacts: Vec<ModpackVersionArtifact>,
) {
    current.platform_mask |= platform_mask;
    for id in platform_ids {
        if !current.platform_ids.contains(&id) {
            current.platform_ids.push(id);
        }
    }
    for artifact in artifacts {
        let exists = current.artifacts.iter().any(|existing| {
            existing.source == artifact.source && existing.version_id == artifact.version_id
        });
        if !exists {
            current.artifacts.push(artifact);
        }
    }
}

fn get_mr_modpack_versions(
    http: &reqwest::blocking::Client,
    project_id: &str,
    offset: u32,
    query_session_id: Option<&str>,
    require_session: bool,
) -> Result<ModpackVersionPage, String> {
    let cache_key =
        version_session_key(format!("modrinth\0{}", project_id.trim()), query_session_id);
    let Some(session) = get_version_session(&cache_key, !require_session || offset == 0) else {
        return Ok(ModpackVersionPage::reset_required());
    };
    let session = session
        .lock()
        .map_err(|_| "整合包版本查询会话锁已损坏".to_string())?;
    if session.modrinth_versions.get().is_none() {
        let history = get_cached_or_fetch_modrinth_versions(http, project_id)?;
        let _ = session.modrinth_versions.set(Ok(history));
    }
    let history = session.modrinth_versions.get().unwrap().as_ref().map_err(Clone::clone)?;
    let start = (offset as usize).min(history.versions.len());
    let end = start.saturating_add(MODPACK_VERSION_PAGE_SIZE).min(history.versions.len());
    Ok(ModpackVersionPage {
        versions: history.versions[start..end].to_vec(),
        updated_versions: Vec::new(),
        source_errors: Vec::new(),
        next_offset: offset.saturating_add((end - start) as u32),
        has_more: end < history.versions.len(),
        reset_required: false,
    })
}

fn valid_archive_url(value: &str) -> bool {
    url::Url::parse(value.trim())
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
}

fn modrinth_archive_file(version: &serde_json::Value) -> Option<(&str, &serde_json::Value)> {
    let id = version["id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    let files = version["files"].as_array()?;
    let mut downloadable = files
        .iter()
        .filter(|file| {
            let Some(url) = file["url"].as_str() else { return false };
            let has_digest = file["hashes"]["sha1"].as_str()
                .is_some_and(|hash| hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
            valid_archive_url(url) && (has_digest || url::Url::parse(url.trim())
                .is_ok_and(|url| crate::downloader::request::is_platform_cdn_url(&url)))
        });
    let first = downloadable.next()?;
    let file = if first["primary"].as_bool() == Some(true) {
        first
    } else {
        downloadable
            .find(|file| file["primary"].as_bool() == Some(true))
            .unwrap_or(first)
    };
    Some((id, file))
}

fn parse_mr_modpack_version_page(
    versions: &[serde_json::Value],
    offset: u32,
    page_size: usize,
) -> FetchedVersionPage {
    let source_page = modrinth_version_page(versions, offset, page_size);
    let source_count = source_page.len();

    let mut results = Vec::new();
    for (page_index, ver) in source_page.iter().enumerate() {
        let Some((version_id, file)) = modrinth_archive_file(ver) else {
            continue;
        };
        let game_versions = ver["game_versions"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let raw_name = file["filename"].as_str().unwrap_or("modpack.mrpack");
        let dl_url = file["url"].as_str().unwrap_or_default().trim().to_string();
        let fname = safe_path_name(raw_name, "文件名").unwrap_or_else(|_| "modpack.mrpack".into());
        let fsize = file["size"].as_u64().unwrap_or(0);
        let sha1 = file["hashes"]["sha1"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let download_urls = dedupe_urls(vec![dl_url.clone()]);
        let published_at = ver["date_published"].as_str().unwrap_or("").to_string();
        let version_id = version_id.to_string();
        let artifact = ModpackVersionArtifact {
            source: "modrinth".to_string(),
            version_id: version_id.clone(),
            download_url: dl_url.clone(),
            download_urls: download_urls.clone(),
            file_name: fname.clone(),
            file_size: fsize,
            sha1: sha1.clone(),
        };
        results.push(ModpackVersionInfo {
            version_name: ver["name"]
                .as_str()
                .unwrap_or(ver["version_number"].as_str().unwrap_or(""))
                .to_string(),
            mc_versions: game_versions,
            download_url: dl_url.clone(),
            download_urls,
            file_name: fname,
            file_size: fsize,
            sha1,
            date: published_at.chars().take(10).collect(),
            version_id,
            artifact_source: "modrinth".to_string(),
            artifacts: vec![artifact],
            published_at,
            source_rank: 0,
            source_order: offset as u64 + page_index as u64,
            platform_mask: 0,
            platform_ids: Vec::new(),
        });
    }
    FetchedVersionPage {
        versions: results,
        source_count,
        total: Some(u32::try_from(versions.len()).unwrap_or(u32::MAX)),
        cf_page_digest: None,
    }
}

fn modrinth_version_page(
    versions: &[serde_json::Value],
    offset: u32,
    page_size: usize,
) -> &[serde_json::Value] {
    let start = (offset as usize).min(versions.len());
    let end = start.saturating_add(page_size).min(versions.len());
    &versions[start..end]
}

fn get_cached_or_fetch_modrinth_versions(
    http: &reqwest::blocking::Client,
    project_id: &str,
) -> Result<Arc<ModrinthVersionHistory>, String> {
    {
        let mut cache = modrinth_version_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.retain(|_, entry| entry.fetched_at.elapsed() < MODPACK_VERSION_CACHE_TTL);
        if let Some(entry) = cache.get(project_id) {
            return Ok(Arc::clone(&entry.history));
        }
    }

    let encoded_project_id = urlencoding::encode(project_id);
    let mirror_url = format!(
        "{}/project/{}/version",
        MODRINTH_MIRROR_API, encoded_project_id
    );
    let official_url = format!(
        "{}/project/{}/version",
        MODRINTH_OFFICIAL_API, encoded_project_id
    );
    let mut versions = fetch_version_page_with_fallback(
        http,
        "Modrinth",
        vec![(mirror_url, false), (official_url, false)],
        None,
        |values, _| modrinth_version_page_matches_project(values, project_id),
        |values| values.iter().any(|version| modrinth_archive_file(version).is_some()),
    )?
    .values;
    // Modrinth 此接口不提供服务端分页，先固定排序后再由会话 cursor 分段消费。
    versions.sort_by(|left, right| {
        right["date_published"]
            .as_str()
            .unwrap_or("")
            .cmp(left["date_published"].as_str().unwrap_or(""))
            .then_with(|| {
                left["id"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(right["id"].as_str().unwrap_or(""))
            })
    });

    let total = versions.len();
    let history = Arc::new(ModrinthVersionHistory {
        versions: parse_mr_modpack_version_page(&versions, 0, total).versions,
        source_total: total,
    });
    let mut cache = modrinth_version_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.retain(|_, entry| entry.fetched_at.elapsed() < MODPACK_VERSION_CACHE_TTL);
    if let Some(entry) = cache.get(project_id) {
        return Ok(Arc::clone(&entry.history));
    }
    if cache.len() >= MAX_MODPACK_VERSION_CACHE_ENTRIES {
        if let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.fetched_at)
            .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest_key);
        }
    }
    cache.insert(
        project_id.to_string(),
        CachedModrinthVersions {
            fetched_at: Instant::now(),
            history: Arc::clone(&history),
        },
    );
    Ok(history)
}

fn get_cf_modpack_versions(
    http: &reqwest::blocking::Client,
    project_id: &str,
    offset: u32,
    query_session_id: Option<&str>,
    require_session: bool,
) -> Result<ModpackVersionPage, String> {
    let cache_key = version_session_key(
        format!("curseforge\0{}", project_id.trim()),
        query_session_id,
    );
    let Some(session) = get_version_session(&cache_key, !require_session || offset == 0) else {
        return Ok(ModpackVersionPage::reset_required());
    };
    let mut guard = session
        .lock()
        .map_err(|_| "整合包版本查询会话锁已损坏".to_string())?;
    let target = (offset as usize).saturating_add(MODPACK_VERSION_PAGE_SIZE);
    let curseforge_official = Arc::clone(&guard.curseforge_official);
    let result = ensure_cf_version_session(
        &mut guard,
        target,
        MODPACK_VERSION_PAGE_SIZE,
        |cursor, size| get_cf_modpack_version_page(http, project_id, cursor, size, &curseforge_official),
    );
    if restart_curseforge_version_session(project_id, &curseforge_official, result.is_err()) {
        drop(guard);
        remove_both_version_session(&cache_key, &session);
        if offset == 0 {
            return get_cf_modpack_versions(http, project_id, offset, query_session_id, require_session);
        }
        return Ok(ModpackVersionPage::reset_required());
    }
    result?;
    Ok(describe_version_session_page(
        &guard,
        offset,
        guard.curseforge.has_more(),
    ))
}

fn ensure_cf_version_session<F>(
    session: &mut BothVersionSession,
    target: usize,
    page_size: usize,
    mut fetch: F,
) -> Result<(), String>
where
    F: FnMut(u32, usize) -> Result<FetchedVersionPage, String>,
{
    let mut pages_left = MAX_CF_VERSION_PAGES_PER_QUERY;
    while session.snapshot.versions.len() < target {
        if let Some(version) = session.curseforge.buffer.pop_front() {
            session.snapshot.versions.push(version);
            continue;
        }
        let state = &mut session.curseforge;
        if state.exhausted || pages_left == 0 {
            break;
        }
        // 显示偏移与平台游标分开；服务器包占用平台条目，但不能让客户端页提前结束。
        pages_left -= 1;
        let page = fetch(state.cursor, page_size)?;
        require_consistent_cf_page(state, &page, page_size)?;
        state.cursor = state.cursor.saturating_add(page.source_count as u32);
        state.total = page.total.or(state.total);
        state.exhausted = version_source_exhausted(state, page.source_count, page_size);
        state.buffer.extend(page.versions);
    }
    Ok(())
}

fn get_cf_modpack_version_page(
    http: &reqwest::blocking::Client,
    project_id: &str,
    offset: u32,
    page_size: usize,
    source: &OnceLock<bool>,
) -> Result<FetchedVersionPage, String> {
    let requested_id = project_id
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or("CurseForge 整合包项目 ID 无效")?;
    let encoded_project_id = urlencoding::encode(project_id);
    let mirror_url = format!(
        "{}/mods/{}/files?pageSize={}&index={}",
        CURSEFORGE_MIRROR_API, encoded_project_id, page_size, offset
    );
    let official_url = format!(
        "{}/mods/{}/files?pageSize={}&index={}",
        CURSEFORGE_OFFICIAL_API, encoded_project_id, page_size, offset
    );
    fetch_cf_modpack_version_page(
        http,
        requested_id,
        offset,
        page_size,
        source,
        [mirror_url, official_url],
    )
}

fn fetch_cf_modpack_version_page(
    http: &reqwest::blocking::Client,
    requested_id: u64,
    offset: u32,
    page_size: usize,
    source: &OnceLock<bool>,
    [mirror_url, official_url]: [String; 2],
) -> Result<FetchedVersionPage, String> {
    // 接受首个完整页后固定端点，游标不能跨端点复用。
    let skip_mirror = curseforge_version_mirror_unavailable(requested_id, false);
    if skip_mirror && source.get() == Some(&false) {
        return Err("CurseForge 镜像无法继续读取版本，请从官方重新读取列表".to_string());
    }
    let candidates = vec![(mirror_url, false), (official_url, true)]
        .into_iter()
        .filter(|(_, official)| *official || !skip_mirror)
        .filter(|(_, official)| source.get().is_none_or(|pinned| pinned == official))
        .collect();
    let fetched = fetch_version_page_with_fallback(
        http,
        "CurseForge",
        candidates,
        Some((offset, page_size)),
        |values, official| {
            if !values.iter().all(|file| {
                file["modId"].as_u64().map_or_else(
                    || curseforge_archive_file(file).is_none(),
                    |mod_id| mod_id == requested_id,
                )
            }) {
                if !official {
                    curseforge_version_mirror_unavailable(requested_id, true);
                }
                return false;
            }
            true
        },
        |values| values.iter().any(|file| {
            file["isServerPack"].as_bool() != Some(true) && curseforge_archive_file(file).is_some()
        }),
    )
    .inspect_err(|_| {
        // 后续页的网络或格式错误也需要重建会话，官方分页必须从零开始。
        if source.get() == Some(&false) {
            curseforge_version_mirror_unavailable(requested_id, true);
        }
    })?;
    let page = parse_cf_modpack_version_page(
        &fetched.values,
        fetched.total,
        offset,
        page_size,
    );
    if page.source_count != 0 || page.total.is_none_or(|total| total <= offset) {
        let _ = source.set(fetched.official_curseforge);
    }
    Ok(page)
}

fn modrinth_version_page_matches_project(values: &[serde_json::Value], project_id: &str) -> bool {
    values.iter().all(|version| {
        version["project_id"].as_str().map_or_else(
            || modrinth_archive_file(version).is_none(),
            |actual| actual == project_id,
        )
    })
}

fn restart_curseforge_version_session(project_id: &str, source: &OnceLock<bool>, page_failed: bool) -> bool {
    source.get() == Some(&false)
        && project_id.parse::<u64>().is_ok_and(|id| curseforge_version_mirror_unavailable(id, page_failed))
}

fn curseforge_version_mirror_unavailable(project_id: u64, record: bool) -> bool {
    static PROJECTS: OnceLock<Mutex<HashMap<u64, Instant>>> = OnceLock::new();
    let mut projects = PROJECTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // 官方重读必须从第一页开始，短期记住异常项目，跨分页会话仍能选中官方。
    projects.retain(|_, seen| seen.elapsed() < MODPACK_VERSION_CACHE_TTL);
    if record {
        if projects.len() >= MAX_BOTH_VERSION_SESSIONS && !projects.contains_key(&project_id) {
            if let Some(oldest) = projects.iter().min_by_key(|(_, seen)| *seen).map(|(id, _)| *id) {
                projects.remove(&oldest);
            }
        }
        projects.insert(project_id, Instant::now());
    }
    projects.contains_key(&project_id)
}

fn parse_cf_modpack_version_page(
    data: &[serde_json::Value],
    total: Option<u32>,
    offset: u32,
    page_size: usize,
) -> FetchedVersionPage {
    let source_count = data.len().min(page_size);
    let mut results = Vec::new();
    for (page_index, file) in data.iter().take(page_size).enumerate() {
        if file["isServerPack"].as_bool() == Some(true) {
            continue;
        }
        let game_versions = file["gameVersions"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let Some((fid, safe_file_name, download_urls)) = curseforge_archive_file(file) else {
            continue;
        };
        let Some(dl_url) = download_urls.first().cloned() else {
            continue;
        };
        let file_size = file["fileLength"].as_u64().unwrap_or(0);
        let sha1 = crate::modpack_sources::sha1_from_curseforge_hashes(&file["hashes"]);
        let published_at = file["fileDate"].as_str().unwrap_or("").to_string();
        let version_id = fid.to_string();
        let sha1 = sha1.unwrap_or_default();
        let artifact = ModpackVersionArtifact {
            source: "curseforge".to_string(),
            version_id: version_id.clone(),
            download_url: dl_url.clone(),
            download_urls: download_urls.clone(),
            file_name: safe_file_name.clone(),
            file_size,
            sha1: sha1.clone(),
        };
        results.push(ModpackVersionInfo {
            version_name: file["displayName"].as_str().unwrap_or("").to_string(),
            mc_versions: game_versions,
            download_url: dl_url,
            download_urls,
            file_name: safe_file_name,
            file_size,
            sha1,
            date: published_at.chars().take(10).collect(),
            version_id,
            artifact_source: "curseforge".to_string(),
            artifacts: vec![artifact],
            published_at,
            source_rank: 1,
            source_order: offset as u64 + page_index as u64,
            platform_mask: 0,
            platform_ids: Vec::new(),
        });
    }
    FetchedVersionPage {
        versions: results,
        source_count,
        total,
        cf_page_digest: curseforge_page_digest(&data[..source_count]),
    }
}

fn curseforge_page_digest(data: &[serde_json::Value]) -> Option<[u8; 32]> {
    let mut ids: Vec<_> = data.iter().filter_map(|file| file["id"].as_u64()).collect();
    if ids.is_empty() {
        return None;
    }
    // 重复页检测包括被过滤的服务端文件，忽略返回顺序。
    ids.sort_unstable();
    let mut digest = Sha256::new();
    for id in ids {
        digest.update(id.to_le_bytes());
    }
    Some(digest.finalize().into())
}

fn curseforge_archive_file(file: &serde_json::Value) -> Option<(u64, String, Vec<String>)> {
    let id = file["id"].as_u64().filter(|id| *id > 0)?;
    let file_name = file["fileName"]
        .as_str()
        .and_then(|name| safe_path_name(name, "文件名").ok());
    let direct = file["downloadUrl"]
        .as_str()
        .filter(|url| valid_archive_url(url));
    // 缺少原文件名时不能用占位名猜 CDN 地址，但仍可使用有效的直链。
    let urls = curseforge_archive_download_candidates(
        id,
        file_name.as_deref().unwrap_or_default(),
        direct.unwrap_or_default(),
    );
    let urls = if crate::modpack_sources::sha1_from_curseforge_hashes(&file["hashes"]).is_none() {
        crate::modpack::download_mirror::ordered_mod_download_urls(urls, false, false)
    } else { urls };
    (!urls.is_empty()).then(|| (id, file_name.unwrap_or_else(|| "modpack.zip".into()), urls))
}

fn fetch_version_page_with_fallback(
    http: &reqwest::blocking::Client,
    platform: &str,
    candidates: Vec<(String, bool)>,
    expected_cf_page: Option<(u32, usize)>,
    matches_project: impl Fn(&[serde_json::Value], bool) -> bool,
    has_downloads: impl Fn(&[serde_json::Value]) -> bool,
) -> Result<FetchedVersionArray, String> {
    let mut errors = Vec::new();
    let mut matching_history = None;
    let mut successful_empty = None;
    for (url, official_curseforge) in candidates {
        match fetch_version_page(http, &url, official_curseforge, expected_cf_page) {
            Ok(page) if page.values.is_empty() => {
                successful_empty = Some(page);
                errors.push(format!("{} 返回空列表", url));
            }
            Ok(page) if matches_project(&page.values, official_curseforge) => {
                if has_downloads(&page.values) {
                    return Ok(page);
                }
                // 全部是旧版或服务端包时先尝试备用源。没有更好的页面时保留源游标。
                matching_history = Some(page);
            }
            Ok(_) => {
                successful_empty = None;
                errors.push(format!("{} 版本记录不完整或项目归属不符", url));
            }
            Err(error) => errors.push(format!("{}: {}", url, error)),
        }
    }
    if let Some(page) = matching_history.or(successful_empty) {
        return Ok(page);
    }
    Err(format!(
        "获取 {} 整合包版本失败: {}",
        platform,
        errors.join("; ")
    ))
}

fn fetch_version_page(
    http: &reqwest::blocking::Client,
    url: &str,
    official_curseforge: bool,
    expected_cf_page: Option<(u32, usize)>,
) -> Result<FetchedVersionArray, String> {
    let mut request = http.get(url).header("Accept", "application/json");
    if official_curseforge {
        request = request.header("x-api-key", &cf_api_key());
    }
    let response = request.send().map_err(|error| error.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status));
    }
    let json: serde_json::Value = response.json().map_err(|error| error.to_string())?;
    let values = if let Some(values) = json.as_array() {
        values.clone()
    } else {
        json["data"]
            .as_array()
            .cloned()
            .ok_or_else(|| "响应格式错误".to_string())?
    };
    let total = json["pagination"]["totalCount"]
        .as_u64()
        .map(|value| u32::try_from(value).unwrap_or(u32::MAX));
    if let Some((offset, page_size)) = expected_cf_page {
        verify_curseforge_page_offset(&json, offset)?;
        if values.len() > page_size {
            return Err("CurseForge 返回的版本数量超过请求范围".to_string());
        }
        if values.is_empty() && total.is_some_and(|total| total > offset) {
            return Err("CurseForge 版本页为空，但仍有未读取的记录".to_string());
        }
    }
    Ok(FetchedVersionArray { values, total, official_curseforge })
}

fn verify_curseforge_page_offset(json: &serde_json::Value, expected: u32) -> Result<(), String> {
    if let Some(index) = json["pagination"].get("index") {
        if index.as_u64() != Some(u64::from(expected)) {
            return Err(format!("CurseForge 返回的页偏移与请求不符，预期 {expected}"));
        }
    }
    Ok(())
}

fn curseforge_archive_download_candidates(
    file_id: u64,
    file_name: &str,
    api_download_url: &str,
) -> Vec<String> {
    let mut urls = Vec::new();
    if file_id > 0 && !file_name.is_empty() {
        let encoded_name = urlencoding::encode(file_name);
        urls.push(format!(
            "https://edge.forgecdn.net/files/{}/{}/{}",
            file_id / 1000,
            file_id % 1000,
            encoded_name
        ));
        urls.push(format!(
            "https://mediafilez.forgecdn.net/files/{}/{}/{}",
            file_id / 1000,
            file_id % 1000,
            encoded_name
        ));
    }
    if !api_download_url.trim().is_empty() {
        urls.push(api_download_url.trim().to_string());
    }
    dedupe_urls(urls)
}

fn normalize_download_urls(
    download_url: String,
    download_urls: Option<Vec<String>>,
) -> Vec<String> {
    let mut urls = download_urls.unwrap_or_default();
    if !download_url.trim().is_empty() {
        urls.push(download_url);
    }
    dedupe_urls(urls)
}

fn dedupe_urls(urls: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    for url in urls {
        let url = url.trim().to_string();
        if url.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        result.push(url);
    }
    result
}

fn apply_archive_metadata(
    request: DownloadRequest,
    metadata: &ArchiveDownloadMetadata,
) -> DownloadRequest {
    // 外层归档同样要受写盘预算约束，即使来源未声明大小。
    let mut request = request.with_max_size(crate::modpack::MAX_MODPACK_TOTAL_SIZE);
    if let Some(size) = metadata.expected_size {
        request = request.with_expected_size(size);
    }
    if let Some(sha1) = metadata.expected_sha1.as_deref() {
        request = request.with_expected_sha1(sha1.to_string());
    } else {
        request = request.with_platform_cdn_only();
    }
    request
}

#[tauri::command]
pub fn install_modpack_direct(
    app_handle: tauri::AppHandle,
    download_url: String,
    download_urls: Option<Vec<String>>,
    file_name: String,
    game_dir: String,
    java_path: String,
    java_mode: Option<String>,
    use_mirror: bool,
    expected_size: Option<u64>,
    expected_sha1: Option<String>,
    progress_id: Option<String>,
    online_account_access_token: Option<String>,
    online_account_uuid: Option<String>,
) -> Result<String, String> {
    if game_dir.trim().is_empty() {
        return Err("游戏目录不能为空，请先在设置中选择 Minecraft 目录".to_string());
    }
    crate::instance::validate_java_classpath_path(
        &crate::instance::resolve_game_dir(&game_dir),
        "游戏目录",
    )?;
    let java_mode = crate::installer::parse_java_selection_mode(java_mode.as_deref());
    let file_name = safe_path_name(&file_name, "文件名")?;
    let archive_metadata = ArchiveDownloadMetadata {
        expected_size: expected_size.filter(|size| *size > 0),
        expected_sha1: expected_sha1
            .map(|value| value.trim().to_string())
            .filter(|value| {
                value.len() == 40 && value.chars().all(|character| character.is_ascii_hexdigit())
            }),
    };
    let download_urls = crate::modpack::download_mirror::ordered_mod_download_urls(
        normalize_download_urls(download_url, download_urls),
        use_mirror, archive_metadata.expected_sha1.is_some(),
    );
    if download_urls.is_empty() {
        return Err("整合包缺少可信下载地址，请刷新版本列表后重试".into());
    }
    let cancel_name = scoped_task_key(&game_dir, &file_name);
    let _cancel_flag = match try_register_cancel_for_progress(&cancel_name, progress_id.as_deref(), Some(&game_dir))
    {
        Ok(flag) => flag,
        Err(error) => {
            let _ = tauri::Emitter::emit(
                &app_handle,
                "install-progress",
                serde_json::json!({
                    "task_id": progress_id, "name": &file_name, "stage": "error", "current": 0, "total": 0, "detail": &error
                }),
            );
            return Err(error);
        }
    };
    let progress_registration =
        crate::installer::ProgressRegistration::new(&cancel_name, progress_id);
    let launch_cancel_name = cancel_name.clone();
    std::thread::Builder::new().name("modpack-install".into()).spawn(move || {
        let _progress_registration = progress_registration;
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            do_install_modpack_direct(
                &app_handle,
                download_urls,
                &file_name,
                &game_dir,
                &java_path,
                java_mode,
                use_mirror,
                &cancel_name,
                archive_metadata,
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
                Err(format!("安装线程崩溃: {}", panic_payload_to_string(payload)).into())
            }
        };
        let user_cancelled = matches!(
            crate::instance::install_stop_reason(&cancel_name),
            Some(crate::instance::InstallStopReason::UserCancelled)
        );
        unregister_cancel(&cancel_name);
        match result {
            Ok(message) => {
                eprintln!("[modpack-dl] {}", message);
                let _ = tauri::Emitter::emit(
                    &app_handle,
                    "install-progress",
                    serde_json::json!({
                        "task_id": _progress_registration.id, "name": file_name, "stage": "done", "current": 1, "total": 1, "detail": message
                    }),
                );
            }
            Err(e) => {
                crate::modpack::emit_modpack_install_failure(
                    &app_handle,
                    &_progress_registration.id,
                    &file_name,
                    user_cancelled,
                    &e,
                );
            }
        }
    }).map_err(|error| {
        unregister_cancel(&launch_cancel_name);
        format!("启动整合包安装线程失败: {error}")
    })?;
    Ok("downloading".to_string())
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

fn modpack_direct_temp_dir(
    game_dir: &str,
    file_name: &str,
    download_urls: &[String],
    metadata: &ArchiveDownloadMetadata,
) -> std::path::PathBuf {
    let mut stable_urls = download_urls.to_vec();
    stable_urls.sort();
    stable_urls.dedup();

    let mut digest = Sha256::new();
    digest.update(game_dir.as_bytes());
    digest.update([0]);
    digest.update(file_name.as_bytes());
    digest.update([0]);
    if let Some(sha1) = metadata.expected_sha1.as_deref() {
        digest.update(b"sha1");
        digest.update(sha1.as_bytes());
    } else {
        digest.update(b"urls");
        for url in stable_urls {
            digest.update(url.as_bytes());
            digest.update([0]);
        }
    }
    if let Some(size) = metadata.expected_size {
        digest.update(size.to_le_bytes());
    }

    std::env::temp_dir()
        .join("oaoi_modpack_dl")
        .join(format!("{:x}", digest.finalize()))
}

struct TempDirGuard {
    path: std::path::PathBuf,
    lease: Option<std::fs::File>,
}

impl TempDirGuard {
    fn new(path: std::path::PathBuf) -> Result<Self, String> {
        let parent = path.parent().ok_or("整合包下载目录缺少父目录")?;
        crate::downloader::fs::ensure_managed_path_safe(parent)?;
        std::fs::create_dir_all(parent).map_err(|error| format!("创建下载缓存失败: {error}"))?;
        let parent = parent.canonicalize().map_err(|error| format!("定位下载缓存失败: {error}"))?;
        let path = parent.join(path.file_name().ok_or("整合包下载缓存名无效")?);
        crate::downloader::fs::ensure_managed_path_safe(&path)?;
        if !reserve_modpack_archive_dir(&path)? {
            return Err("同一个整合包仍在下载或安装".to_string());
        }
        let mut guard = Self { path, lease: None };
        guard.lease = Some(lock_modpack_archive_dir(&guard.path)
            .map_err(|error| format!("锁定整合包下载缓存失败: {error}"))?);
        std::fs::create_dir_all(&guard.path).map_err(|error| format!("创建整合包下载缓存失败: {error}"))?;
        prune_modpack_archive_cache(&parent, MODPACK_ARCHIVE_CACHE_BYTES);
        Ok(guard)
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn cleanup(&mut self) -> Result<(), String> {
        let root = self.path.parent().ok_or("整合包下载目录缺少父目录")?;
        remove_modpack_archive_dir(root, &self.path)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let had_lease = self.lease.is_some();
        if let Some(lease) = self.lease.take() {
            release_modpack_archive_dir(&self.path, lease);
        }
        unregister_modpack_archive_dir(&self.path);
        if had_lease {
            if let Some(root) = self.path.parent() {
                prune_modpack_archive_cache(root, MODPACK_ARCHIVE_CACHE_BYTES);
            }
        }
    }
}

fn active_modpack_archive_dirs() -> &'static Mutex<HashSet<std::path::PathBuf>> {
    static ACTIVE: OnceLock<Mutex<HashSet<std::path::PathBuf>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn reserve_modpack_archive_dir(path: &std::path::Path) -> Result<bool, String> {
    let mut active = active_modpack_archive_dirs()
        .lock().map_err(|_| "整合包下载缓存锁异常".to_string())?;
    Ok(active.insert(path.to_path_buf()))
}

fn unregister_modpack_archive_dir(path: &std::path::Path) {
    if let Ok(mut active) = active_modpack_archive_dirs().lock() {
        active.remove(path);
    }
}

fn modpack_archive_lease_path(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let name = path.file_name().and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::other("整合包缓存名无效"))?;
    if name.len() != 64 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(std::io::Error::other("整合包缓存名无效"));
    }
    Ok(path.with_file_name(format!(".lease-{name}")))
}

fn lock_modpack_archive_dir(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let lock_path = modpack_archive_lease_path(path)?;
    crate::downloader::fs::ensure_managed_path_safe(&lock_path).map_err(std::io::Error::other)?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 目录旁持有独占文件，其他进程也不能回收正在写入或解包的目录。
        options.share_mode(0);
    }
    options.open(lock_path)
}

fn release_modpack_archive_dir(path: &std::path::Path, lease: std::fs::File) {
    drop(lease);
    if let Ok(lock_path) = modpack_archive_lease_path(path) {
        let _ = std::fs::remove_file(lock_path);
    }
}

fn modpack_archive_dir_stats(path: &std::path::Path) -> Option<(std::time::SystemTime, u64)> {
    modpack_archive_lease_path(path).ok()?;
    crate::downloader::fs::ensure_managed_path_safe(path).ok()?;
    let mut modified = std::fs::symlink_metadata(path).ok()?.modified().ok()?;
    let mut size = 0u64;
    for entry in std::fs::read_dir(path).ok()? {
        let entry = entry.ok()?;
        // 出现未知目录或重解析点时保留缓存，避免递归清理外部数据。
        let member = entry.path();
        crate::downloader::fs::ensure_managed_path_safe(&member).ok()?;
        let metadata = std::fs::symlink_metadata(member).ok()?;
        if !metadata.is_file() {
            return None;
        }
        size = size.saturating_add(metadata.len());
        modified = modified.max(metadata.modified().ok()?);
    }
    Some((modified, size))
}

fn remove_modpack_archive_dir(root: &std::path::Path, path: &std::path::Path) -> Result<(), String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    if !path.exists() {
        return Ok(());
    }
    let resolved = path.canonicalize().map_err(|error| format!("定位整合包临时目录失败: {error}"))?;
    if resolved.parent() != Some(root) || modpack_archive_dir_stats(&resolved).is_none() {
        return Err("整合包临时目录不在缓存内或含有非下载文件".to_string());
    }
    std::fs::remove_dir_all(resolved).map_err(|error| format!("临时目录清理失败: {error}"))
}

fn prune_modpack_archive_cache(
    root: &std::path::Path,
    byte_limit: u64,
) {
    static PRUNING: Mutex<()> = Mutex::new(());
    let Ok(_pruning) = PRUNING.try_lock() else { return };
    let active = match active_modpack_archive_dirs().lock() {
        Ok(active) => active.clone(),
        Err(_) => return,
    };
    let Ok(entries) = std::fs::read_dir(root) else { return };
    let mut entries = entries.flatten().filter_map(|entry| {
        let path = entry.path();
        if active.contains(&path) {
            return None;
        }
        let (modified, size) = modpack_archive_dir_stats(&path)?;
        Some((modified, size, path))
    }).collect::<Vec<_>>();
    entries.sort_unstable_by_key(|(modified, _, _)| *modified);
    let mut bytes = entries.iter().fold(0u64, |total, (_, size, _)| total.saturating_add(*size));
    for (modified, size, path) in entries {
        if bytes <= byte_limit && modified.elapsed().map_or(true, |age| age < MODPACK_ARCHIVE_CACHE_TTL) {
            continue;
        }
        // 快照之后启动的下载仍由进程登记和独占租约共同保护。
        if !reserve_modpack_archive_dir(&path).unwrap_or(false) {
            continue;
        }
        if let Ok(lease) = lock_modpack_archive_dir(&path) {
            if modpack_archive_dir_stats(&path) == Some((modified, size)) {
                match remove_modpack_archive_dir(root, &path) {
                    Ok(()) => bytes = bytes.saturating_sub(size),
                    Err(error) => eprintln!("[modpack-dl] 清理缓存失败: {error}"),
                }
            }
            release_modpack_archive_dir(&path, lease);
        }
        unregister_modpack_archive_dir(&path);
    }
}

fn do_install_modpack_direct(
    app_handle: &tauri::AppHandle,
    download_urls: Vec<String>,
    file_name: &str,
    game_dir: &str,
    java_path: &str,
    java_mode: crate::installer::JavaSelectionMode,
    use_mirror: bool,
    cancel_name: &str,
    archive_metadata: ArchiveDownloadMetadata,
    authorize_download: impl FnOnce() -> Result<(), String>,
) -> Result<String, crate::modpack::ModpackInstallError> {
    let _ = tauri::Emitter::emit(
        app_handle,
        "install-progress",
        serde_json::json!({
            "task_id": crate::installer::progress_task_id(cancel_name),
            "name": file_name, "stage": "downloading", "current": 0, "total": 1, "detail": format!("正在下载 {}...", file_name)
        }),
    );

    let mut tmp_dir = TempDirGuard::new(modpack_direct_temp_dir(
        game_dir,
        file_name,
        &download_urls,
        &archive_metadata,
    ))?;
    let tmp_path = tmp_dir.path().join(file_name);
    let (downloaded, pack, archive) = download_modpack_archive_with_fallbacks(
        app_handle,
        &download_urls,
        file_name,
        cancel_name,
        &tmp_path,
        &archive_metadata,
    )?;
    let total_size = std::fs::metadata(&tmp_path)
        .map(|m| m.len())
        .unwrap_or(downloaded);

    let _ = tauri::Emitter::emit(
        app_handle,
        "install-progress",
        serde_json::json!({
            "task_id": crate::installer::progress_task_id(cancel_name),
            "name": file_name, "stage": "downloading", "current": total_size, "total": total_size, "detail": "下载完成"
        }),
    );

    if is_cancelled(cancel_name) {
        return Err("用户取消安装".to_string().into());
    }

    eprintln!(
        "[modpack-dl] 下载完成 ({:.1} MB), 开始安装...",
        downloaded as f64 / 1048576.0
    );

    let result = crate::modpack::install_detected_modpack(
        app_handle,
        archive,
        game_dir,
        java_path,
        java_mode,
        use_mirror,
        Some(file_name),
        cancel_name,
        pack,
        authorize_download,
    );

    match result {
        Ok(message) => {
            if let Err(error) = tmp_dir.cleanup() {
                eprintln!("[modpack-dl] 安装成功，临时文件稍后清理: {}", error);
            }
            Ok(message)
        }
        Err(error) => Err(error),
    }
}

fn emit_download_progress(
    app_handle: &tauri::AppHandle,
    file_name: &str,
    task_id: &str,
    downloaded: u64,
    total_size: u64,
) {
    if total_size > 0 {
        let pct = (downloaded as f64 / total_size as f64 * 100.0) as u64;
        let _ = tauri::Emitter::emit(
            app_handle,
            "install-progress",
            serde_json::json!({
                "task_id": task_id, "name": file_name, "stage": "downloading",
                "current": downloaded, "total": total_size,
                "detail": format!("{:.1}MB / {:.1}MB ({}%)", downloaded as f64 / 1048576.0, total_size as f64 / 1048576.0, pct)
            }),
        );
    } else {
        let _ = tauri::Emitter::emit(
            app_handle,
            "install-progress",
            serde_json::json!({
                "task_id": task_id, "name": file_name, "stage": "downloading",
                "current": downloaded, "total": 0,
                "detail": format!("已下载 {:.1}MB", downloaded as f64 / 1048576.0)
            }),
        );
    }
}

fn modpack_archive_download_options() -> DownloadEngineOptions {
    let mut options = DownloadEngineOptions::default();
    options.max_global_connections = DownloadEngineOptions::default_global_connection_limit();
    options.max_connections_per_file = options.max_global_connections;
    options.max_active_files = 1;
    options.candidate_no_progress_timeout = Duration::from_secs(10);
    options.candidate_retry_delay = Duration::from_secs(15);
    options.source_cooldown_duration = Duration::from_secs(15);
    options.read_timeout = Duration::from_secs(15);
    options
}

fn download_modpack_archive_with_fallbacks(
    app_handle: &tauri::AppHandle,
    download_urls: &[String],
    file_name: &str,
    cancel_name: &str,
    tmp_path: &std::path::Path,
    archive_metadata: &ArchiveDownloadMetadata,
) -> Result<(u64, crate::modpack::ModpackMeta, zip::ZipArchive<crate::modpack::DownloadedModpackReader>), String> {
    use crate::installer::{archive_download_error, try_archive_candidates, ArchiveCandidateError};
    let candidates = download_urls
        .iter()
        .filter(|url| !url.trim().is_empty())
        .cloned()
        .map(DownloadCandidate::new)
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Err("没有可用整合包下载地址".to_string());
    }
    let options = modpack_archive_download_options();
    let max_connections = options.max_global_connections;
    let pool = install_download_pool(cancel_name, max_connections);
    let manager = DownloadManager::with_options_and_pool(options, pool)?;
    let _manager_registration = register_download_manager(cancel_name, &manager);

    try_archive_candidates(
        candidates,
        Some(cancel_name),
        |candidate, retry, alternate_source_available| {
            let request = retry.map(|request| *request).unwrap_or_else(|| {
                apply_archive_metadata(
                    DownloadRequest::new("modpack-archive", vec![candidate], tmp_path),
                    archive_metadata,
                )
            }).with_alternate_source(alternate_source_available);
            let app_for_event = app_handle.clone();
            let file_name_for_event = file_name.to_string();
            let task_id_for_event = crate::installer::progress_task_id(cancel_name);
            let result = manager
                .download_one_with_source_wait(request, false, move |event| {
                    if let DownloadEvent::Progress(progress) = event {
                        emit_download_progress(
                            &app_for_event,
                            &file_name_for_event,
                            &task_id_for_event,
                            progress.downloaded,
                            progress.total.unwrap_or(0),
                        );
                    }
                })
                .map_err(archive_download_error)?;
            if is_cancelled(cancel_name) {
                return Err(ArchiveCandidateError::Local("用户取消下载".to_string()));
            }

            crate::downloader::fs::ensure_managed_path_safe(tmp_path)
                .map_err(ArchiveCandidateError::Local)?;
            match crate::modpack::detect_downloaded_modpack(tmp_path, cancel_name) {
                Ok((pack, archive)) => Ok((result.bytes, pack, archive)),
                Err(ArchiveCandidateError::Invalid(error)) => {
                    // 只淘汰已完成的无效候选，网络中断留下的断点仍可续传。
                    std::fs::remove_file(tmp_path).map_err(|cleanup_error| {
                        ArchiveCandidateError::Local(format!(
                            "清理无效整合包下载失败: {} ({})",
                            error, cleanup_error
                        ))
                    })?;
                    Err(ArchiveCandidateError::Invalid(error))
                }
                Err(error) => Err(error),
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_result(title: &str) -> ModpackResult {
        ModpackResult {
            title: title.to_string(),
            description: String::new(),
            author: "author".to_string(),
            downloads: 0,
            icon_url: String::new(),
            icon_urls: Vec::new(),
            mr_url: String::new(),
            cf_url: String::new(),
            project_id: title.to_string(),
            mr_project_id: title.to_string(),
            cf_project_id: String::new(),
            slug: title.to_string(),
            source: String::new(),
        }
    }

    fn platform_result(source: &str, title: &str, slug: &str, author: &str) -> ModpackResult {
        let mut result = test_result(title);
        result.source = source.to_string();
        result.slug = slug.to_string();
        result.author = author.to_string();
        if source == "curseforge" {
            result.project_id = "22".to_string();
            result.mr_project_id.clear();
            result.cf_project_id = "22".to_string();
            result.cf_url = "https://www.curseforge.com/test".to_string();
        } else {
            result.project_id = "mr-id".to_string();
            result.mr_project_id = "mr-id".to_string();
            result.cf_project_id.clear();
            result.mr_url = "https://modrinth.com/test".to_string();
        }
        result
    }

    fn version_result(
        id: &str,
        name: &str,
        mc_versions: &str,
        date: &str,
        file_name: &str,
        url: &str,
    ) -> ModpackVersionInfo {
        ModpackVersionInfo {
            version_name: name.to_string(),
            mc_versions: mc_versions.to_string(),
            download_url: url.to_string(),
            download_urls: vec![url.to_string()],
            file_name: file_name.to_string(),
            file_size: 1,
            sha1: String::new(),
            date: date.to_string(),
            version_id: id.to_string(),
            artifact_source: String::new(),
            artifacts: Vec::new(),
            published_at: format!("{}T12:00:00Z", date),
            source_rank: 0,
            source_order: 0,
            platform_mask: 0,
            platform_ids: Vec::new(),
        }
    }

    fn version_page(
        versions: &[ModpackVersionInfo],
        offset: u32,
        page_size: usize,
    ) -> FetchedVersionPage {
        let start = (offset as usize).min(versions.len());
        let end = start.saturating_add(page_size).min(versions.len());
        FetchedVersionPage {
            versions: versions[start..end].to_vec(),
            source_count: end - start,
            total: Some(u32::try_from(versions.len()).unwrap_or(u32::MAX)),
            cf_page_digest: None,
        }
    }

    #[test]
    fn 单独_cf来源过滤服务器包后补足客户端分页() {
        let source = (0..65)
            .map(|index| {
                version_result(
                    &index.to_string(),
                    "pack",
                    "1.21",
                    "2026-01-01",
                    "pack.zip",
                    "https://example.invalid/pack.zip",
                )
            })
            .collect::<Vec<_>>();
        let mut session = BothVersionSession::default();
        let mut cursors = Vec::new();
        let mut fetch = |cursor, size| {
            cursors.push(cursor);
            let mut page = version_page(&source, cursor, size);
            page.versions
                .retain(|v| v.version_id.parse::<u32>().unwrap() >= 20 && v.version_id != "25");
            Ok(page)
        };
        ensure_cf_version_session(&mut session, 20, 20, &mut fetch).unwrap();
        assert_eq!(both_version_session_page(&session, 0).len(), 20);
        ensure_cf_version_session(&mut session, 40, 20, &mut fetch).unwrap();
        ensure_cf_version_session(&mut session, 60, 20, &mut fetch).unwrap();
        let all = [0, 20, 40]
            .into_iter()
            .flat_map(|offset| both_version_session_page(&session, offset))
            .map(|v| v.version_id.parse::<u32>().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(all, (20..65).filter(|id| *id != 25).collect::<Vec<_>>());
        ensure_cf_version_session(&mut session, 20, 20, |_, _| panic!("重复读取不应再次请求"))
            .unwrap();
        assert_eq!(cursors, vec![0, 20, 40, 60]);
    }

    #[test]
    fn 单独_cf来源半页请求失败允许从原游标重试() {
        let source = (0..40)
            .map(|index| {
                version_result(
                    &index.to_string(),
                    "pack",
                    "1.21",
                    "2026-01-01",
                    "pack.zip",
                    "https://example.invalid/pack.zip",
                )
            })
            .collect::<Vec<_>>();
        let mut session = BothVersionSession::default();
        let result = ensure_cf_version_session(&mut session, 20, 20, |cursor, size| {
            if cursor > 0 {
                return Err("网络失败".into());
            }
            let mut page = version_page(&source, cursor, size);
            page.versions.remove(0);
            Ok(page)
        });
        assert!(result.is_err());
        assert_eq!(session.snapshot.versions.len(), 19);
        ensure_cf_version_session(&mut session, 20, 20, |cursor, size| {
            assert_eq!(cursor, 20);
            Ok(version_page(&source, cursor, size))
        })
        .unwrap();
        assert_eq!(
            both_version_session_page(&session, 0)
                .last()
                .unwrap()
                .version_id,
            "20"
        );
    }

    #[test]
    fn 矛盾的空页只暂停_curseforge_游标并允许重试() {
        let mut session = BothVersionSession::default();
        session.curseforge.cursor = 50;
        session.curseforge.total = Some(51);
        session.curseforge.successful = true;
        session.modrinth.exhausted = true;
        let empty = |cursor, _| {
            assert_eq!(cursor, 50);
            Ok(super::FetchedVersionPage {
                versions: Vec::new(), source_count: 0, total: Some(51), cf_page_digest: None,
            })
        };
        assert!(ensure_cf_version_session(&mut session, 1, 50, empty).is_err());
        assert!(super::ensure_both_version_session(
            &mut session, 1, 50, |_, _| panic!("已到末页"), empty,
        ).is_err());
        assert_eq!(session.curseforge.cursor, 50);
        assert!(session.curseforge.has_more());
        let source = [version_result(
            "51", "pack", "1.21", "2026-01-01", "pack.zip", "https://example.invalid/pack.zip",
        )];
        ensure_cf_version_session(&mut session, 1, 50, |cursor, size| {
            assert_eq!(cursor, 50);
            let mut page = version_page(&source, 0, size);
            page.total = Some(51);
            Ok(page)
        }).unwrap();
        assert_eq!(session.snapshot.versions[0].version_id, "51");
        assert!(!session.curseforge.has_more());
    }

    #[test]
    fn curseforge重复的原始服务端包页不推进游标() {
        let mut session = BothVersionSession::default();
        let data = [serde_json::json!({"id":7,"isServerPack":true})];
        let error = ensure_cf_version_session(&mut session, 1, 1, |offset, size| {
            Ok(super::parse_cf_modpack_version_page(&data, None, offset, size))
        })
        .unwrap_err();
        assert!(error.contains("重复返回"));
        assert_eq!(session.curseforge.cursor, 1);
    }

    #[test]
    fn curseforge过滤结果时限制每轮取页且保留下轮游标() {
        let mut session = BothVersionSession::default();
        session.modrinth.exhausted = true;
        let fetch = |offset, size| {
            let data = [serde_json::json!({"id":offset + 1,"isServerPack":true})];
            Ok(super::parse_cf_modpack_version_page(&data, None, offset, size))
        };
        let page_limit = super::MAX_CF_VERSION_PAGES_PER_QUERY as u32;
        ensure_cf_version_session(&mut session, 1, 1, fetch).unwrap();
        assert_eq!(session.curseforge.cursor, page_limit);
        assert!(session.curseforge.has_more());

        ensure_both_version_session(
            &mut session, 1, 1, |_, _| panic!("已到末页"), fetch,
        )
        .unwrap();
        assert_eq!(session.curseforge.cursor, page_limit * 2);
        let page = super::describe_version_session_page(&session, 0, session.curseforge.has_more());
        assert!(page.versions.is_empty());
        assert!(page.has_more);
        assert_eq!(page.next_offset, 0);
    }

    #[test]
    fn one_successful_search_platform_keeps_results() {
        let page = describe_project_search_page(
            ModpackSearchCursor {
                modrinth: Some(0),
                curseforge: Some(20),
                ..ModpackSearchCursor::default()
            },
            Some(Ok((
                ProjectSourcePage {
                    projects: vec![test_result("test")],
                    total: Some(5),
                },
                ProjectSearchEndpoint::Mirror,
            ))),
            Some(Err("network error".to_string())),
        )
        .unwrap();
        assert_eq!(page.projects.len(), 1);
        assert!(page.has_more);
        assert_eq!(page.next_cursor.modrinth, Some(1));
        assert_eq!(
            page.next_cursor.modrinth_endpoint,
            Some(ProjectSearchEndpoint::Mirror)
        );
        assert_eq!(page.next_cursor.curseforge, None);
        assert_eq!(page.source_errors[0].source, "curseforge");
    }

    #[test]
    fn both_failed_search_platforms_return_error() {
        let error = describe_project_search_page(
            ModpackSearchCursor {
                modrinth: Some(0),
                curseforge: Some(0),
                ..ModpackSearchCursor::default()
            },
            Some(Err("mr error".to_string())),
            Some(Err("cf error".to_string())),
        )
        .err()
        .unwrap();
        assert!(error.contains("mr error"));
        assert!(error.contains("cf error"));
    }

    #[test]
    fn 搜索后续页沿用首页端点并保留失败原因() {
        let mut seen = Vec::new();
        let (_, endpoint) = fetch_project_page(None, |source| {
            seen.push(source);
            if source == ProjectSearchEndpoint::Mirror {
                return Err("镜像暂不可用".into());
            }
            Ok(ProjectSourcePage {
                projects: vec![test_result("首页")],
                total: Some(22),
            })
        })
        .unwrap();
        assert_eq!(
            seen,
            [
                ProjectSearchEndpoint::Mirror,
                ProjectSearchEndpoint::Official
            ]
        );
        seen.clear();
        let error = fetch_project_page(Some(endpoint), |source| {
            seen.push(source);
            Err("官方暂不可用".into())
        })
        .err()
        .unwrap();
        assert_eq!(error, "官方暂不可用");
        assert_eq!(seen, [ProjectSearchEndpoint::Official]);
    }

    #[test]
    fn modrinth_version_page_uses_offset_without_refetching() {
        let versions = (0..45)
            .map(|index| serde_json::json!({ "id": index }))
            .collect::<Vec<_>>();
        let page = modrinth_version_page(&versions, 20, MODPACK_VERSION_PAGE_SIZE);
        assert_eq!(page.len(), 20);
        assert_eq!(page[0]["id"].as_u64(), Some(20));
        assert_eq!(
            modrinth_version_page(&versions, 40, MODPACK_VERSION_PAGE_SIZE).len(),
            5
        );
    }

    #[test]
    fn curseforge_仅过滤服务端整合包并保留源游标() {
        let files = vec![
            serde_json::json!({"id": 1, "fileName": "server.zip", "isServerPack": true}),
            serde_json::json!({"id": 2, "fileName": "client.zip", "isServerPack": false}),
            serde_json::json!({"id": 3, "fileName": "legacy.zip"}),
        ];
        let page = parse_cf_modpack_version_page(&files, Some(13), 10, 3);
        assert_eq!(page.source_count, 3);
        assert_eq!(page.total, Some(13));
        assert_eq!(page.versions.len(), 2);
        assert_eq!(page.versions[0].version_id, "2");
        assert_eq!(page.versions[0].source_order, 11);
        assert_eq!(page.versions[1].version_id, "3");
        assert_eq!(page.versions[1].source_order, 12);
    }

    #[test]
    fn curseforge_整页服务端包不会提前终止分页() {
        let mut state = VersionSourceState::default();
        let servers = vec![
            serde_json::json!({"id": 1, "isServerPack": true}),
            serde_json::json!({"id": 2, "isServerPack": true}),
        ];
        apply_source_page(
            &mut state,
            "cf",
            "CurseForge",
            2,
            Ok(parse_cf_modpack_version_page(&servers, Some(3), 0, 2)),
        );
        assert_eq!(state.cursor, 2);
        assert!(state.buffer.is_empty());
        assert!(!state.exhausted);
        let clients = vec![serde_json::json!({
            "id": 3, "fileName": "client.zip", "isServerPack": false
        })];
        let page = parse_cf_modpack_version_page(&clients, Some(3), state.cursor, 2);
        apply_source_page(&mut state, "cf", "CurseForge", 2, Ok(page));
        assert_eq!(state.cursor, 3);
        assert!(state.exhausted);
        assert_eq!(state.buffer.len(), 1);
        assert_eq!(state.buffer[0].version_id, "cf:3");
    }

    #[test]
    fn 整合包镜像没有可用版本时请求备用列表() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr());
        let worker = std::thread::spawn(move || {
            for expected in ["/mirror", "/official"] {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), expected);
                let body = if expected == "/mirror" {
                    r#"[{"id":"related","project_id":"other","files":[{"url":"https://cdn.modrinth.com/other.mrpack"}]}]"#
                } else {
                    r#"[{"id":"release","project_id":"expected","files":[{"url":"https://cdn.modrinth.com/pack.mrpack"}]},{"id":"older","project_id":"expected"},{}]"#
                };
                request
                    .respond(tiny_http::Response::from_string(body))
                    .unwrap();
            }
        });
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .no_proxy()
            .build()
            .unwrap();
        let page = fetch_version_page_with_fallback(
            &client,
            "Modrinth",
            vec![
                (format!("{base}/mirror"), false),
                (format!("{base}/official"), false),
            ],
            None,
            |values, _| super::modrinth_version_page_matches_project(values, "expected"),
            |values| values.iter().any(|version| super::modrinth_archive_file(version).is_some()),
        )
        .unwrap();
        worker.join().unwrap();
        let parsed = super::parse_mr_modpack_version_page(&page.values, 0, 3);
        assert_eq!(parsed.source_count, 3);
        assert_eq!(parsed.versions.len(), 1);
        assert_eq!(parsed.versions[0].version_id, "release");
    }

    #[test]
    fn 整合包镜像后续页异常会要求从官方首页重建() {
        use super::{fetch_cf_modpack_version_page, restart_curseforge_version_session};
        use std::sync::OnceLock;

        for (project, status, invalid_body) in [
            (539_470_898_u64, 503, "upstream unavailable"),
            (539_470_899_u64, 200, r#"{"data":{}}"#),
            (539_470_900_u64, 200, r#"{"data":[],"pagination":{"index":0}}"#),
        ] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let base = format!("http://{}", server.server_addr());
            let worker = std::thread::spawn(move || {
                let first = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(first.url(), "/mirror?index=0");
                let page = serde_json::json!([{
                    "id": 33_000_023, "modId": project, "fileName": "pack.zip"
                }]);
                first
                    .respond(tiny_http::Response::from_string(page.to_string()))
                    .unwrap();

                let next = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(next.url(), "/mirror?index=1");
                next.respond(tiny_http::Response::from_string(invalid_body).with_status_code(status))
                    .unwrap();
            });
            let client = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(5))
                .no_proxy()
                .build()
                .unwrap();
            let selected = OnceLock::new();
            let read = |offset| {
                fetch_cf_modpack_version_page(
                    &client,
                    project,
                    offset,
                    1,
                    &selected,
                    [
                        format!("{base}/mirror?index={offset}"),
                        "invalid-test-url".to_string(),
                    ],
                )
            };
            assert_eq!(read(0).unwrap().versions.len(), 1);
            assert_eq!(selected.get(), Some(&false));
            assert!(read(1).is_err());
            worker.join().unwrap();
            assert!(restart_curseforge_version_session(&project.to_string(), &selected, false));
            assert!(super::curseforge_version_mirror_unavailable(project, false));
        }
    }

    #[test]
    fn archive_metadata_is_written_to_download_request() {
        let request = DownloadRequest::new(
            "test",
            vec![DownloadCandidate::new(
                "https://example.invalid/file.mrpack",
            )],
            "file.mrpack",
        );
        let request = apply_archive_metadata(
            request,
            &ArchiveDownloadMetadata {
                expected_size: Some(1234),
                expected_sha1: Some("0123456789012345678901234567890123456789".to_string()),
            },
        );
        assert_eq!(request.expected_size, Some(1234));
        assert!(request
            .check_size_limit(crate::modpack::MAX_MODPACK_TOTAL_SIZE + 1)
            .is_err());
        assert_eq!(
            request.expected_sha1.as_deref(),
            Some("0123456789012345678901234567890123456789")
        );
    }

    #[test]
    fn same_title_different_project_identity_is_not_merged() {
        let merged = collect_platform_project_results(
            vec![platform_result(
                "modrinth",
                "Same title",
                "first-pack",
                "Alice",
            )],
            vec![platform_result(
                "curseforge",
                "Same title",
                "second-pack",
                "Bob",
            )],
        );
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn 同名同作者的跨平台项目分别保留各自标识() {
        let merged = collect_platform_project_results(
            vec![platform_result("modrinth", "Pack", "same-pack", "Alice")],
            vec![platform_result("curseforge", "Pack", "same-pack", "Alice")],
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].source, "modrinth");
        assert_eq!(merged[0].project_id, "mr-id");
        assert_eq!(merged[1].source, "curseforge");
        assert_eq!(merged[1].project_id, "22");
    }

    #[test]
    fn 重复平台项目只按该平台的真实标识去重() {
        let mr = platform_result("modrinth", "Pack A", "foo-bar", "Alice");
        let cf = platform_result("curseforge", "Pack B", "foo-bar", "Alice");
        let merged = collect_platform_project_results(
            vec![mr.clone(), mr],
            vec![cf.clone(), cf],
        );
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn both_sources_merge_matching_versions_and_keep_unique_versions() {
        let mut mr_common = version_result(
            "mr-common",
            "Release 1",
            "1.20.1",
            "2026-08-20",
            "release-1.mrpack",
            "https://cdn.modrinth.com/common",
        );
        mr_common.file_size = 111;
        mr_common.sha1 = "1111111111111111111111111111111111111111".to_string();
        let mr = vec![
            mr_common,
            version_result(
                "mr-only",
                "MR only",
                "1.20.1",
                "2026-08-19",
                "mr-only.mrpack",
                "https://cdn.modrinth.com/mr-only",
            ),
        ];
        let mut cf_common = version_result(
            "100",
            "Release 1",
            "1.20.1, Forge",
            "2026-08-20",
            "release-1.zip",
            "https://edge.forgecdn.net/common",
        );
        cf_common.file_size = 222;
        cf_common.sha1 = "2222222222222222222222222222222222222222".to_string();
        cf_common.published_at = "2026-08-20T13:00:00Z".to_string();
        let cf = vec![
            cf_common,
            version_result(
                "101",
                "CF only",
                "1.20.1, Forge",
                "2026-08-18",
                "cf-only.zip",
                "https://edge.forgecdn.net/cf-only",
            ),
        ];

        let merged = merge_cross_platform_versions(mr, cf);

        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].version_name, "Release 1");
        assert_eq!(
            merged[0].download_urls,
            vec!["https://cdn.modrinth.com/common".to_string()]
        );
        assert_eq!(merged[0].file_name, "release-1.mrpack");
        assert_eq!(merged[0].file_size, 111);
        assert_eq!(merged[0].sha1, "1111111111111111111111111111111111111111");
        assert_eq!(merged[0].artifact_source, "modrinth");
        assert_eq!(merged[0].artifacts.len(), 2);
        let cf_artifact = merged[0]
            .artifacts
            .iter()
            .find(|artifact| artifact.source == "curseforge")
            .unwrap();
        assert_eq!(cf_artifact.file_name, "release-1.zip");
        assert_eq!(cf_artifact.file_size, 222);
        assert_eq!(cf_artifact.sha1, "2222222222222222222222222222222222222222");
        assert_eq!(
            cf_artifact.download_urls,
            vec!["https://edge.forgecdn.net/common".to_string()]
        );
        assert!(merged.iter().any(|item| item.version_name == "MR only"));
        assert!(merged.iter().any(|item| item.version_name == "CF only"));
    }

    #[test]
    fn same_platform_versions_with_same_display_identity_are_kept_by_id() {
        let merged = merge_cross_platform_versions(
            vec![
                version_result(
                    "mr-first",
                    "Release 1",
                    "1.20.1",
                    "2026-08-20",
                    "release-1.mrpack",
                    "https://cdn.modrinth.com/first",
                ),
                version_result(
                    "mr-second",
                    "Release 1",
                    "1.20.1",
                    "2026-08-20",
                    "release-1.mrpack",
                    "https://cdn.modrinth.com/second",
                ),
            ],
            Vec::new(),
        );

        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|item| item.version_id == "mr:mr-first"));
        assert!(merged.iter().any(|item| item.version_id == "mr:mr-second"));
    }

    #[test]
    fn loose_cross_platform_release_identity_does_not_merge() {
        let mr = version_result(
            "mr-id",
            "Release 1",
            "1.20.1",
            "2026-08-20",
            "mr-build.mrpack",
            "https://cdn.modrinth.com/mr",
        );
        let cf = version_result(
            "100",
            "Release 1",
            "1.20.1, Forge",
            "2026-08-20",
            "cf-build.zip",
            "https://edge.forgecdn.net/cf",
        );
        let merged = merge_cross_platform_versions(vec![mr], vec![cf]);

        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn combined_snapshot_uses_global_published_order() {
        let older = version_result(
            "mr-older",
            "Older",
            "1.20.1",
            "2026-08-18",
            "older.mrpack",
            "https://cdn.modrinth.com/older",
        );
        let newer = version_result(
            "mr-newer",
            "Newer",
            "1.20.1",
            "2026-08-22",
            "newer.mrpack",
            "https://cdn.modrinth.com/newer",
        );
        let middle = version_result(
            "cf-middle",
            "Middle",
            "1.20.1, Forge",
            "2026-08-20",
            "middle.zip",
            "https://edge.forgecdn.net/middle",
        );

        let snapshot = merge_cross_platform_versions(vec![older, newer], vec![middle]);

        assert_eq!(snapshot[0].version_name, "Newer");
        assert_eq!(snapshot[1].version_name, "Middle");
        assert_eq!(snapshot[2].version_name, "Older");
    }

    #[test]
    fn incremental_session_only_adds_artifacts_to_returned_prefix() {
        let mut mr_match = version_result(
            "mr-later",
            "Release 1",
            "1.20.1",
            "2026-08-20",
            "release-1.mrpack",
            "https://cdn.modrinth.com/release-1",
        );
        mr_match.published_at = "2026-08-16T12:00:00Z".to_string();
        let mut mr_old_one = version_result(
            "mr-old-one",
            "MR old one",
            "1.20.1",
            "2026-08-18",
            "mr-old-one.mrpack",
            "https://cdn.modrinth.com/mr-old-one",
        );
        mr_old_one.published_at = "2026-08-18T12:00:00Z".to_string();
        let mut mr_old_two = version_result(
            "mr-old-two",
            "MR old two",
            "1.20.1",
            "2026-08-17",
            "mr-old-two.mrpack",
            "https://cdn.modrinth.com/mr-old-two",
        );
        mr_old_two.published_at = "2026-08-17T12:00:00Z".to_string();
        let mr_versions = vec![mr_old_one, mr_old_two, mr_match];
        let cf_versions = vec![version_result(
            "100",
            "Release 1",
            "1.20.1, Forge",
            "2026-08-20",
            "release-1.zip",
            "https://edge.forgecdn.net/release-1",
        )];
        let mut session = BothVersionSession::default();

        ensure_both_version_session(
            &mut session,
            1,
            2,
            |offset, page_size| Ok(version_page(&mr_versions, offset, page_size)),
            |offset, page_size| Ok(version_page(&cf_versions, offset, page_size)),
        )
        .unwrap();
        let original = session.snapshot.versions[0].clone();
        assert_eq!(original.artifacts.len(), 1);

        ensure_both_version_session(
            &mut session,
            4,
            2,
            |offset, page_size| Ok(version_page(&mr_versions, offset, page_size)),
            |offset, page_size| Ok(version_page(&cf_versions, offset, page_size)),
        )
        .unwrap();

        let page = describe_version_session_page(&session, 1, false);
        assert_eq!(page.updated_versions.len(), 1);
        let patch = &page.updated_versions[0];
        assert_eq!(patch.offset, 0);
        let frozen = &patch.version;
        assert_eq!(frozen.artifacts.len(), 2);
        assert_eq!(frozen.artifacts[0], original.artifacts[0]);
        assert_eq!(frozen.artifacts[1].version_id, "mr:mr-later");
        assert_eq!(frozen.version_id, original.version_id);
        assert_eq!(frozen.version_id, "cf:100");
        assert_eq!(frozen.artifact_source, "curseforge");
        assert_eq!(frozen.file_name, "release-1.zip");
        assert!(!session
            .snapshot
            .versions
            .iter()
            .any(|version| version.version_id == "mr:mr-later"));
    }

    #[test]
    fn incremental_merge_keeps_global_order_across_source_pages() {
        let mr = (1..=40)
            .rev()
            .filter(|rank| rank % 2 == 0)
            .map(|rank| {
                let id = format!("mr-{rank:02}");
                let name = format!("MR {rank:02}");
                let file_name = format!("mr-{rank:02}.mrpack");
                let mut version = version_result(
                    &id,
                    &name,
                    "1.20.1",
                    "2026-08-20",
                    &file_name,
                    "https://example.invalid/mr",
                );
                version.published_at = format!("2026-08-20T12:00:{rank:03}Z");
                version
            })
            .collect::<Vec<_>>();
        let cf = (1..=40)
            .rev()
            .filter(|rank| rank % 2 == 1)
            .map(|rank| {
                let id = format!("cf-{rank:02}");
                let name = format!("CF {rank:02}");
                let file_name = format!("cf-{rank:02}.zip");
                let mut version = version_result(
                    &id,
                    &name,
                    "1.20.1, Forge",
                    "2026-08-20",
                    &file_name,
                    "https://example.invalid/cf",
                );
                version.published_at = format!("2026-08-20T12:00:{rank:03}Z");
                version
            })
            .collect::<Vec<_>>();
        let mut session = BothVersionSession::default();

        for target in [20, 40] {
            ensure_both_version_session(
                &mut session,
                target,
                5,
                |offset, page_size| Ok(version_page(&mr, offset, page_size)),
                |offset, page_size| Ok(version_page(&cf, offset, page_size)),
            )
            .unwrap();
        }

        let first = both_version_session_page(&session, 0);
        let second = both_version_session_page(&session, 20);
        let ids = first
            .iter()
            .chain(&second)
            .map(|version| version.version_id.clone())
            .collect::<Vec<_>>();
        let unique = ids.iter().cloned().collect::<HashSet<_>>();

        assert_eq!((first.len(), second.len()), (20, 20));
        assert_eq!(ids.len(), unique.len());
        assert!(session
            .snapshot
            .versions
            .windows(2)
            .all(|pair| pair[0].published_at >= pair[1].published_at));
    }

    #[test]
    fn incremental_session_continues_past_two_hundred_versions() {
        let mr_offsets = Arc::new(Mutex::new(Vec::new()));
        let cf_offsets = Arc::new(Mutex::new(Vec::new()));
        let mr_seen = mr_offsets.clone();
        let cf_seen = cf_offsets.clone();
        let mr_versions = (0..240)
            .map(|index| {
                let id = format!("mr-{index:03}");
                let name = format!("MR {index:03}");
                let file_name = format!("mr-{index:03}.mrpack");
                let mut version = version_result(
                    &id,
                    &name,
                    "1.20.1",
                    "2026-08-20",
                    &file_name,
                    "https://example.invalid/mr",
                );
                version.published_at = format!("2026-08-20T12:00:{:03}Z", 239 - index);
                version
            })
            .collect::<Vec<_>>();
        let mut session = BothVersionSession::default();

        ensure_both_version_session(
            &mut session,
            220,
            50,
            move |offset, page_size| {
                mr_seen.lock().unwrap().push(offset);
                Ok(version_page(&mr_versions, offset, page_size))
            },
            move |offset, _| {
                cf_seen.lock().unwrap().push(offset);
                Ok(FetchedVersionPage {
                    versions: Vec::new(),
                    source_count: 0,
                    total: Some(0),
                    cf_page_digest: None,
                })
            },
        )
        .unwrap();

        assert_eq!(*mr_offsets.lock().unwrap(), vec![0, 50, 100, 150, 200]);
        assert_eq!(*cf_offsets.lock().unwrap(), vec![0]);
        assert_eq!(session.snapshot.versions.len(), 220);
        assert_eq!(both_version_session_page(&session, 200).len(), 20);
        assert!(session
            .snapshot
            .versions
            .windows(2)
            .all(|pair| pair[0].published_at >= pair[1].published_at));
    }

    #[test]
    fn failed_source_remains_frozen_for_the_session() {
        let mr_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cf_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first_mr_calls = mr_calls.clone();
        let first_cf_calls = cf_calls.clone();
        let cf_versions = vec![version_result(
            "100",
            "CF only",
            "1.20.1, Forge",
            "2026-08-20",
            "cf-only.zip",
            "https://edge.forgecdn.net/cf-only",
        )];
        let mut session = BothVersionSession::default();

        ensure_both_version_session(
            &mut session,
            20,
            10,
            move |_, _| {
                first_mr_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err("temporary failure".to_string())
            },
            move |offset, page_size| {
                first_cf_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(version_page(&cf_versions, offset, page_size))
            },
        )
        .unwrap();

        ensure_both_version_session(
            &mut session,
            20,
            10,
            |_, _| panic!("已冻结会话不应重新请求 Modrinth"),
            |_, _| panic!("已耗尽会话不应重新请求 CurseForge"),
        )
        .unwrap();

        assert_eq!(mr_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(cf_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let page = describe_version_session_page(
            &session,
            0,
            session.modrinth.has_more() || session.curseforge.has_more(),
        );
        assert_eq!(page.versions.len(), 1);
        assert!(!page.has_more);
        assert_eq!(page.source_errors.len(), 1);
        assert_eq!(page.source_errors[0].source, "modrinth");
        assert!(page.source_errors[0].message.contains("temporary failure"));
    }

    #[test]
    fn both_version_session_cache_expires_after_ttl() {
        let mut cache = HashMap::new();
        let now = Instant::now();
        let first = get_version_session_in(&mut cache, "expiry", now, true).unwrap();
        let accessed = now + Duration::from_secs(30);
        let reused = get_version_session_in(&mut cache, "expiry", accessed, false).unwrap();
        let expired_at = accessed + BOTH_VERSION_SESSION_TTL + Duration::from_millis(1);
        assert!(Arc::ptr_eq(&first, &reused));
        assert!(get_version_session_in(&mut cache, "expiry", expired_at, false).is_none());
        let restarted = get_version_session_in(&mut cache, "expiry", expired_at, true).unwrap();
        assert!(!Arc::ptr_eq(&first, &restarted));
    }

    #[test]
    fn concurrent_both_version_requests_extend_session_once() {
        let cache_key = format!("concurrent-{}", std::process::id());
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mr_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cf_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mr_versions = Arc::new(
            (0..20)
                .map(|index| {
                    let id = format!("mr-{index:02}");
                    let name = format!("MR {index:02}");
                    let file_name = format!("mr-{index:02}.mrpack");
                    version_result(
                        &id,
                        &name,
                        "1.20.1",
                        "2026-08-20",
                        &file_name,
                        "https://example.invalid/mr",
                    )
                })
                .collect::<Vec<_>>(),
        );
        let handles = (0..8)
            .map(|_| {
                let cache_key = cache_key.clone();
                let barrier = barrier.clone();
                let mr_calls = mr_calls.clone();
                let cf_calls = cf_calls.clone();
                let mr_versions = mr_versions.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let session = get_version_session(&cache_key, true).unwrap();
                    let mut guard = session.lock().unwrap();
                    ensure_both_version_session(
                        &mut guard,
                        20,
                        20,
                        |offset, page_size| {
                            mr_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(10));
                            Ok(version_page(&mr_versions, offset, page_size))
                        },
                        |_, _| {
                            cf_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Ok(FetchedVersionPage {
                                versions: Vec::new(),
                                source_count: 0,
                                total: Some(0),
                                cf_page_digest: None,
                            })
                        },
                    )
                    .unwrap();
                    assert_eq!(both_version_session_page(&guard, 0).len(), 20);
                    drop(guard);
                    session
                })
            })
            .collect::<Vec<_>>();
        let sessions = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();

        assert!(sessions
            .iter()
            .skip(1)
            .all(|session| Arc::ptr_eq(&sessions[0], session)));
        assert_eq!(mr_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(cf_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        remove_both_version_session(&cache_key, &sessions[0]);
    }

    #[test]
    fn combined_version_ids_are_platform_scoped() {
        let merged = merge_cross_platform_versions(
            vec![version_result(
                "123",
                "MR",
                "1.20.1",
                "2026-08-20",
                "mr.mrpack",
                "https://cdn.modrinth.com/mr",
            )],
            vec![version_result(
                "123",
                "CF",
                "1.20.1",
                "2026-08-19",
                "cf.zip",
                "https://edge.forgecdn.net/cf",
            )],
        );

        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|item| item.version_id == "mr:123"));
        assert!(merged.iter().any(|item| item.version_id == "cf:123"));
    }

    #[test]
    fn archive_candidates_follow_selected_source_order() {
        let official = "https://cdn.modrinth.com/data/project/version/pack.mrpack";
        let mirror = "https://mod.mcimirror.top/data/project/version/pack.mrpack";
        let mirror_first = crate::modpack::download_mirror::ordered_mod_download_urls(vec![official.to_string()], true, true);
        assert_eq!(mirror_first, vec![mirror.to_string(), official.to_string()]);

        let official_first = crate::modpack::download_mirror::ordered_mod_download_urls(vec![official.to_string()], false, true);
        assert_eq!(
            official_first,
            vec![official.to_string(), mirror.to_string()]
        );
    }

    #[test]
    fn archive_resume_directory_is_stable_and_task_scoped() {
        let metadata = ArchiveDownloadMetadata {
            expected_size: Some(123),
            expected_sha1: Some("0123456789012345678901234567890123456789".to_string()),
        };
        let first = modpack_direct_temp_dir(
            "E:/game-a",
            "pack.mrpack",
            &["https://example.invalid/a".to_string()],
            &metadata,
        );
        let repeated = modpack_direct_temp_dir(
            "E:/game-a",
            "pack.mrpack",
            &["https://example.invalid/a".to_string()],
            &metadata,
        );
        let other_game = modpack_direct_temp_dir(
            "E:/game-b",
            "pack.mrpack",
            &["https://example.invalid/a".to_string()],
            &metadata,
        );
        assert_eq!(first, repeated);
        assert_ne!(first, other_game);
    }

    #[test]
    fn archive_download_uses_downloader_global_limit() {
        let options = modpack_archive_download_options();
        assert_eq!(
            options.max_global_connections,
            DownloadEngineOptions::default_global_connection_limit()
        );
        assert_eq!(
            options.max_connections_per_file,
            options.max_global_connections
        );
    }
}
