use crate::instance::cf_api_key;
use crate::modcn::{contains_chinese, load_modcn, search_modcn_fuzzy};
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Serialize, Clone)]
pub struct OnlineModResult {
    pub slug: String,
    pub title: String,
    pub cn_title: String,
    pub description: String,
    pub author: String,
    pub downloads: u64,
    pub icon_url: String,
    pub project_id: String,
    pub mr_url: String,
    pub cf_url: String,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum OnlineModSearchResponse {
    Results(Vec<OnlineModResult>),
    Page(OnlineModSearchPage),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OnlineModSearchPage {
    results: Vec<OnlineModResult>,
    source_errors: Vec<OnlineModSearchError>,
}

#[derive(Serialize)]
struct OnlineModSearchError {
    source: &'static str,
    message: String,
}

struct SourceSearchResults {
    results: Vec<OnlineModResult>,
    incomplete: Option<String>,
}

impl SourceSearchResults {
    fn complete(results: Vec<OnlineModResult>) -> Self {
        Self {
            results,
            incomplete: None,
        }
    }
}

const MAX_CN_SEARCH_TERMS: usize = 12;
const MAX_PARALLEL_SEARCH_TERMS: usize = 3;
const MAX_ONLINE_RESULTS: usize = 120;
const RELAX_RESULT_TARGET: usize = 24;
static ONLINE_SEARCH_GENERATION: AtomicU64 = AtomicU64::new(0);

#[tauri::command]
pub async fn search_online_mods(
    query: String,
    mc_version: String,
    loader: String,
    project_type: Option<String>,
    compatibility_mc_version: Option<String>,
    include_page_info: Option<bool>,
) -> Result<OnlineModSearchResponse, String> {
    let ptype = project_type.unwrap_or_else(|| "mod".to_string());
    // 全部版本搜索不设版本过滤，但 Loader 兼容规则仍使用实际实例版本。
    let compatibility_mc_version = compatibility_mc_version.unwrap_or_else(|| mc_version.clone());
    let generation = ONLINE_SEARCH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let page = tokio::task::spawn_blocking(move || {
        search_online_mods_blocking(
            &query,
            &mc_version,
            &compatibility_mc_version,
            &loader,
            &ptype,
            generation,
        )
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))??;
    ensure_search_is_current(generation)?;
    Ok(if include_page_info.unwrap_or(false) {
        OnlineModSearchResponse::Page(page)
    } else {
        OnlineModSearchResponse::Results(page.results)
    })
}

fn search_online_mods_blocking(
    query: &str,
    mc_version: &str,
    compatibility_mc_version: &str,
    loader: &str,
    project_type: &str,
    generation: u64,
) -> Result<OnlineModSearchPage, String> {
    ensure_search_is_current(generation)?;
    let http = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
        .build()
        .map_err(|e| e.to_string())?;

    let query = query.trim();

    let modcn = load_modcn();

    let fuzzy_matches = if contains_chinese(query) {
        search_modcn_fuzzy(query, modcn)
    } else {
        vec![]
    };
    let search_terms = build_search_terms(query, &fuzzy_matches);

    eprintln!(
        "[search] 原始查询: '{}', 实际搜索词: {:?}",
        query, search_terms
    );

    let mut all: Vec<OnlineModResult> = Vec::new();
    let mut batches = Vec::new();

    // 中文查询分批并发，控制平台请求数。
    for (chunk_idx, chunk) in search_terms.chunks(MAX_PARALLEL_SEARCH_TERMS).enumerate() {
        ensure_search_is_current(generation)?;
        let base_idx = chunk_idx * MAX_PARALLEL_SEARCH_TERMS;
        std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .enumerate()
                .map(|(offset, term)| {
                    let http = http.clone();
                    s.spawn(move || {
                        let mr = search_modrinth_with_fallbacks(
                            &http,
                            term,
                            mc_version,
                            compatibility_mc_version,
                            loader,
                            project_type,
                            generation,
                        );
                        let cf = search_curseforge_with_fallbacks(
                            &http,
                            term,
                            mc_version,
                            compatibility_mc_version,
                            loader,
                            project_type,
                            generation,
                        );
                        (base_idx + offset, mr, cf)
                    })
                })
                .collect();

            for (offset, handle) in handles.into_iter().enumerate() {
                match handle.join() {
                    Ok(batch) => batches.push(batch),
                    Err(_) => batches.push((
                        base_idx + offset,
                        Err("搜索线程异常退出".to_string()),
                        Err("搜索线程异常退出".to_string()),
                    )),
                }
            }
        });
        ensure_search_is_current(generation)?;
    }

    batches.sort_by_key(|(idx, _, _)| *idx);
    let mut successful_sources = 0usize;
    let mut search_errors: Vec<OnlineModSearchError> = Vec::new();
    for (_, mr_res, cf_res) in batches {
        for (source, result) in [("modrinth", mr_res), ("curseforge", cf_res)] {
            match result {
                Ok(SourceSearchResults {
                    results,
                    incomplete,
                }) => {
                    successful_sources += 1;
                    append_results(&mut all, results);
                    if let Some(message) = incomplete {
                        record_search_source_error(&mut search_errors, source, message);
                    }
                }
                Err(message) => record_search_source_error(&mut search_errors, source, message),
            }
        }
    }
    ensure_search_is_current(generation)?;
    if !search_errors.is_empty() {
        let messages = search_errors
            .iter()
            .map(|error| format!("{}: {}", error.source, error.message))
            .collect::<Vec<_>>()
            .join("; ");
        if successful_sources == 0 {
            return Err(format!("在线搜索失败: {}", messages));
        }
        eprintln!("[search] 部分搜索源失败: {}", messages);
    }

    let mut en_to_cn: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for entry in modcn {
        if !entry.cn_name.is_empty()
            && contains_chinese(&entry.cn_name)
            && !entry.en_name.is_empty()
        {
            en_to_cn
                .entry(entry.en_name.to_lowercase())
                .or_insert_with(|| entry.cn_name.clone());
        }
    }
    for r in all.iter_mut() {
        if !r.cn_title.is_empty() {
            continue;
        }
        let title_lower = r.title.to_lowercase();
        let slug_lower = r.slug.to_lowercase();
        if let Some(cn) = en_to_cn.get(&title_lower) {
            r.cn_title = cn.clone();
            continue;
        }
        let slug_spaced = slug_lower.replace('-', " ").replace('_', " ");
        if let Some(cn) = en_to_cn.get(&slug_spaced) {
            r.cn_title = cn.clone();
            continue;
        }
        for entry in modcn {
            if entry.cn_name.is_empty() || !contains_chinese(&entry.cn_name) {
                continue;
            }
            let en_lower = entry.en_name.to_lowercase();
            if en_lower.is_empty() {
                continue;
            }
            if title_lower.contains(&en_lower)
                || en_lower.contains(&title_lower)
                || slug_spaced == en_lower
            {
                r.cn_title = entry.cn_name.clone();
                break;
            }
        }
    }

    if project_type != "mod" || query.is_empty() {
        all.sort_by(|a, b| b.downloads.cmp(&a.downloads));
    }
    if all.len() > MAX_ONLINE_RESULTS {
        all.truncate(MAX_ONLINE_RESULTS);
    }
    eprintln!("[search] 返回 {} 个结果 (type={})", all.len(), project_type);
    ensure_search_is_current(generation)?;
    Ok(OnlineModSearchPage {
        results: all,
        source_errors: search_errors,
    })
}

fn record_search_source_error(
    errors: &mut Vec<OnlineModSearchError>,
    source: &'static str,
    message: String,
) {
    // 中文检索可能发起多个检索词，任一词失败都表示此来源结果不完整。
    if !errors.iter().any(|error| error.source == source) {
        errors.push(OnlineModSearchError { source, message });
    }
}

fn ensure_search_is_current(generation: u64) -> Result<(), String> {
    if ONLINE_SEARCH_GENERATION.load(Ordering::SeqCst) == generation {
        Ok(())
    } else {
        Err("搜索已被新请求替代".to_string())
    }
}

fn build_search_terms(query: &str, fuzzy_matches: &[(String, String, i32)]) -> Vec<String> {
    let mut terms = Vec::new();
    push_search_term(&mut terms, query);
    for (en, _, _) in fuzzy_matches.iter().take(MAX_CN_SEARCH_TERMS) {
        push_search_term(&mut terms, en);
    }
    if terms.is_empty() {
        terms.push(String::new());
    }
    terms
}

fn push_search_term(terms: &mut Vec<String>, term: &str) {
    let trimmed = term.trim();
    if trimmed.is_empty() {
        return;
    }
    let normalized = trimmed.to_lowercase();
    if !terms.iter().any(|t| t.to_lowercase() == normalized) {
        terms.push(trimmed.to_string());
    }
}

fn should_relax_results(count: usize, query: &str) -> bool {
    count < RELAX_RESULT_TARGET || (!query.is_empty() && count < 40)
}

fn merge_result(all: &mut Vec<OnlineModResult>, incoming: OnlineModResult) {
    if incoming.slug.is_empty() && incoming.title.is_empty() {
        return;
    }

    if let Some(existing) = all.iter_mut().find(|r| is_same_result(r, &incoming)) {
        merge_result_fields(existing, incoming);
    } else {
        all.push(incoming);
    }
}

fn is_same_result(a: &OnlineModResult, b: &OnlineModResult) -> bool {
    // 下载接口只接受一个项目 ID，跨平台条目必须保留各自的下载入口。
    let a_platform = result_platform(a);
    if a_platform.is_none() || a_platform != result_platform(b) {
        return false;
    }
    if !a.project_id.is_empty() && !b.project_id.is_empty() {
        return a.project_id == b.project_id;
    }
    if !a.mr_url.is_empty() && a.mr_url == b.mr_url {
        return true;
    }
    if !a.cf_url.is_empty() && a.cf_url == b.cf_url {
        return true;
    }

    let a_slug = a.slug.trim().to_lowercase();
    let b_slug = b.slug.trim().to_lowercase();
    if a_slug.is_empty() || a_slug != b_slug {
        return false;
    }
    true
}

fn result_platform(result: &OnlineModResult) -> Option<&'static str> {
    if result.project_id.starts_with("cf_") {
        Some("curseforge")
    } else if !result.project_id.is_empty() || !result.mr_url.is_empty() {
        Some("modrinth")
    } else if !result.cf_url.is_empty() {
        Some("curseforge")
    } else {
        None
    }
}

fn merge_result_fields(existing: &mut OnlineModResult, incoming: OnlineModResult) {
    if existing.cn_title.is_empty() {
        existing.cn_title = incoming.cn_title;
    }
    if existing.description.is_empty() {
        existing.description = incoming.description;
    }
    if existing.author.is_empty() {
        existing.author = incoming.author;
    }
    if existing.icon_url.is_empty() {
        existing.icon_url = incoming.icon_url;
    }
    if existing.mr_url.is_empty() {
        existing.mr_url = incoming.mr_url;
    }
    if existing.cf_url.is_empty() {
        existing.cf_url = incoming.cf_url;
    }
    if existing.downloads < incoming.downloads {
        existing.downloads = incoming.downloads;
    }

    if existing.project_id.is_empty() {
        existing.project_id = incoming.project_id;
    }
}

fn search_modrinth_with_fallbacks(
    http: &reqwest::blocking::Client,
    query: &str,
    mc_version: &str,
    compatibility_mc_version: &str,
    loader: &str,
    project_type: &str,
    generation: u64,
) -> Result<SourceSearchResults, String> {
    let mut results = Vec::new();
    let mut succeeded = false;
    let mut errors = Vec::new();
    ensure_search_is_current(generation)?;
    append_search_attempt(
        &mut results,
        &mut succeeded,
        &mut errors,
        "精确条件",
        do_modrinth_search(
            http,
            query,
            mc_version,
            compatibility_mc_version,
            loader,
            project_type,
        ),
    );

    let can_relax_loader = project_type == "mod" && !loader.is_empty() && loader != "vanilla";
    if can_relax_loader && should_relax_results(results.len(), query) {
        ensure_search_is_current(generation)?;
        append_search_attempt(
            &mut results,
            &mut succeeded,
            &mut errors,
            "忽略 Loader",
            do_modrinth_search(
                http,
                query,
                mc_version,
                compatibility_mc_version,
                "",
                project_type,
            ),
        );
    }

    if project_type == "mod" && !mc_version.is_empty() && should_relax_results(results.len(), query)
    {
        ensure_search_is_current(generation)?;
        append_search_attempt(
            &mut results,
            &mut succeeded,
            &mut errors,
            "忽略版本与 Loader",
            do_modrinth_search(http, query, "", compatibility_mc_version, "", project_type),
        );
    }

    finish_search_attempts(results, succeeded, errors)
}

fn search_curseforge_with_fallbacks(
    http: &reqwest::blocking::Client,
    query: &str,
    mc_version: &str,
    compatibility_mc_version: &str,
    loader: &str,
    project_type: &str,
    generation: u64,
) -> Result<SourceSearchResults, String> {
    let mut results = Vec::new();
    let mut succeeded = false;
    let mut errors = Vec::new();
    ensure_search_is_current(generation)?;
    append_search_attempt(
        &mut results,
        &mut succeeded,
        &mut errors,
        "精确条件",
        do_curseforge_search(
            http,
            query,
            mc_version,
            compatibility_mc_version,
            loader,
            project_type,
        ),
    );

    let can_relax_loader = project_type == "mod" && !loader.is_empty() && loader != "vanilla";
    if can_relax_loader && should_relax_results(results.len(), query) {
        ensure_search_is_current(generation)?;
        append_search_attempt(
            &mut results,
            &mut succeeded,
            &mut errors,
            "忽略 Loader",
            do_curseforge_search(
                http,
                query,
                mc_version,
                compatibility_mc_version,
                "",
                project_type,
            ),
        );
    }

    if project_type == "mod" && !mc_version.is_empty() && should_relax_results(results.len(), query)
    {
        ensure_search_is_current(generation)?;
        append_search_attempt(
            &mut results,
            &mut succeeded,
            &mut errors,
            "忽略版本与 Loader",
            do_curseforge_search(http, query, "", compatibility_mc_version, "", project_type),
        );
    }

    finish_search_attempts(results, succeeded, errors)
}

fn append_results(all: &mut Vec<OnlineModResult>, incoming: Vec<OnlineModResult>) {
    for item in incoming {
        merge_result(all, item);
    }
}

fn append_search_attempt(
    results: &mut Vec<OnlineModResult>,
    succeeded: &mut bool,
    errors: &mut Vec<String>,
    label: &str,
    attempt: Result<SourceSearchResults, String>,
) {
    match attempt {
        Ok(incoming) => {
            *succeeded = true;
            append_results(results, incoming.results);
            if let Some(error) = incoming.incomplete {
                errors.push(format!("{}: {}", label, error));
            }
        }
        Err(error) => errors.push(format!("{}: {}", label, error)),
    }
}

fn finish_search_attempts(
    results: Vec<OnlineModResult>,
    succeeded: bool,
    errors: Vec<String>,
) -> Result<SourceSearchResults, String> {
    if succeeded {
        // 放宽条件可以显示结果，但前端仍需知道哪部分查询失败并允许重试。
        Ok(SourceSearchResults {
            results,
            incomplete: (!errors.is_empty()).then(|| errors.join("; ")),
        })
    } else {
        Err(errors.join("; "))
    }
}

fn modrinth_search_facets(
    mc_version: &str,
    compatibility_mc_version: &str,
    loader: &str,
    project_type: &str,
) -> String {
    let mr_type = match project_type {
        "resourcepack" => "resourcepack",
        "shader" => "shader",
        _ => "mod",
    };
    let mut facets = vec![vec![format!("project_type:{}", mr_type)]];
    if !mc_version.is_empty() {
        facets.push(vec![format!("versions:{}", mc_version)]);
    }
    if !loader.is_empty() && !loader.eq_ignore_ascii_case("vanilla") && project_type == "mod" {
        // 同组为或条件；兼容判断与版本过滤分开，避免全部版本搜索漏掉旧版 NeoForge 的 Forge 项目。
        facets.push(
            crate::mod_download::compatible_mod_loaders(loader, compatibility_mc_version)
                .iter()
                .map(|value| format!("categories:{}", value))
                .collect(),
        );
    }
    serde_json::to_string(&facets).expect("字符串列表可序列化")
}

fn do_modrinth_search(
    http: &reqwest::blocking::Client,
    query: &str,
    mc_version: &str,
    compatibility_mc_version: &str,
    loader: &str,
    project_type: &str,
) -> Result<SourceSearchResults, String> {
    let facets_str =
        modrinth_search_facets(mc_version, compatibility_mc_version, loader, project_type);
    let sort_index = if query.is_empty() {
        "downloads"
    } else {
        "relevance"
    };

    let url = format!(
        "https://api.modrinth.com/v2/search?query={}&facets={}&limit=80&index={}",
        urlencoding::encode(query),
        urlencoding::encode(&facets_str),
        sort_index,
    );

    let resp = http
        .get(&url)
        .send()
        .map_err(|e| format!("搜索请求失败: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Modrinth HTTP {}", resp.status()));
    }
    let json: serde_json::Value = resp.json().map_err(|e| format!("解析响应失败: {}", e))?;

    let mut results = Vec::new();
    {
        let hits = json["hits"].as_array().ok_or("Modrinth 搜索响应缺少结果列表")?;
        for hit in hits {
            let slug = hit["slug"].as_str().unwrap_or("").to_string();
            let mr_path = match project_type {
                "resourcepack" => "resourcepack",
                "shader" => "shader",
                _ => "mod",
            };
            results.push(OnlineModResult {
                mr_url: format!("https://modrinth.com/{}/{}", mr_path, slug),
                cf_url: String::new(),
                cn_title: String::new(),
                slug,
                title: hit["title"].as_str().unwrap_or("").to_string(),
                description: hit["description"].as_str().unwrap_or("").to_string(),
                author: hit["author"].as_str().unwrap_or("").to_string(),
                downloads: hit["downloads"].as_u64().unwrap_or(0),
                icon_url: hit["icon_url"].as_str().unwrap_or("").to_string(),
                project_id: hit["project_id"].as_str().unwrap_or("").to_string(),
            });
        }
    }
    Ok(SourceSearchResults::complete(results))
}

fn do_curseforge_search(
    http: &reqwest::blocking::Client,
    query: &str,
    mc_version: &str,
    compatibility_mc_version: &str,
    loader: &str,
    project_type: &str,
) -> Result<SourceSearchResults, String> {
    search_curseforge_compatible_loaders(
        loader,
        compatibility_mc_version,
        project_type,
        |candidate| {
            do_curseforge_search_one_loader(http, query, mc_version, candidate, project_type)
        },
    )
}

fn search_curseforge_compatible_loaders(
    loader: &str,
    compatibility_mc_version: &str,
    project_type: &str,
    mut search: impl FnMut(&str) -> Result<Vec<OnlineModResult>, String>,
) -> Result<SourceSearchResults, String> {
    let loaders = if project_type == "mod" {
        crate::mod_download::compatible_mod_loaders(loader, compatibility_mc_version)
    } else {
        vec![loader]
    };
    let mut results = Vec::new();
    let mut succeeded = false;
    let mut errors = Vec::new();
    for candidate in loaders {
        append_search_attempt(
            &mut results,
            &mut succeeded,
            &mut errors,
            candidate,
            search(candidate).map(SourceSearchResults::complete),
        );
    }
    finish_search_attempts(results, succeeded, errors)
}

fn do_curseforge_search_one_loader(
    http: &reqwest::blocking::Client,
    query: &str,
    mc_version: &str,
    loader: &str,
    project_type: &str,
) -> Result<Vec<OnlineModResult>, String> {
    let loader_type = match loader {
        "forge" => "1",
        "fabric" => "4",
        "quilt" => "5",
        "neoforge" => "6",
        _ => "0",
    };
    let class_id = match project_type {
        "resourcepack" => "12",
        "shader" => "6552",
        _ => "6",
    };
    // CurseForge 排序字段 2 表示热度，6 表示下载量。
    let sort_field = if query.is_empty() { "6" } else { "1" };

    let mut url = format!(
        "https://api.curseforge.com/v1/mods/search?gameId=432&classId={}&searchFilter={}&pageSize=50&sortField={}&sortOrder=desc",
        class_id,
        urlencoding::encode(query),
        sort_field,
    );
    if !mc_version.is_empty() && project_type == "mod" {
        url.push_str(&format!("&gameVersion={}", urlencoding::encode(mc_version)));
    }
    if loader_type != "0" && project_type == "mod" {
        url.push_str(&format!("&modLoaderType={}", loader_type));
    }

    let resp = http
        .get(&url)
        .header("x-api-key", &cf_api_key())
        .header("Accept", "application/json")
        .send()
        .map_err(|e| format!("CurseForge 请求失败: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("CurseForge HTTP {}", resp.status()));
    }

    let json: serde_json::Value = resp
        .json()
        .map_err(|e| format!("CurseForge 解析失败: {}", e))?;

    let mut results = Vec::new();
    {
        let data = json["data"].as_array().ok_or("CurseForge 搜索响应缺少结果列表")?;
        for item in data {
            let authors = item["authors"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|a| a["name"].as_str())
                .unwrap_or("");
            let logo = item["logo"]["url"].as_str().unwrap_or("");
            let id = item["id"].as_u64().unwrap_or(0);
            let cf_url = item["links"]["websiteUrl"]
                .as_str()
                .unwrap_or("")
                .to_string();
            results.push(OnlineModResult {
                slug: item["slug"].as_str().unwrap_or("").to_string(),
                title: item["name"].as_str().unwrap_or("").to_string(),
                cn_title: String::new(),
                description: item["summary"].as_str().unwrap_or("").to_string(),
                author: authors.to_string(),
                downloads: item["downloadCount"].as_u64().unwrap_or(0),
                icon_url: logo.to_string(),
                project_id: format!("cf_{}", id),
                mr_url: String::new(),
                cf_url,
            });
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_search_is_current, finish_search_attempts, is_same_result, merge_result,
        OnlineModResult, ONLINE_SEARCH_GENERATION,
    };
    use std::sync::atomic::Ordering;

    #[test]
    fn legacy_neoforge_搜索同时包含forge且新版保持隔离() {
        for (mc, expected) in [
            ("1.20.1", vec!["neoforge", "forge"]),
            ("1.20.2", vec!["neoforge"]),
        ] {
            let facets: serde_json::Value =
                serde_json::from_str(&super::modrinth_search_facets(mc, mc, "neoforge", "mod"))
                    .unwrap();
            assert_eq!(
                facets[2],
                serde_json::json!(expected
                    .iter()
                    .map(|loader| format!("categories:{loader}"))
                    .collect::<Vec<_>>())
            );
            let mut called = Vec::new();
            super::search_curseforge_compatible_loaders("neoforge", mc, "mod", |candidate| {
                called.push(candidate.to_string());
                Ok(Vec::new())
            })
            .unwrap();
            assert_eq!(called, expected);
        }
    }

    #[test]
    fn 全部版本搜索保留实例兼容上下文且不添加版本过滤() {
        for (mc, expected) in [
            ("1.20.1", vec!["categories:neoforge", "categories:forge"]),
            ("1.20.2", vec!["categories:neoforge"]),
            ("", vec!["categories:neoforge"]),
        ] {
            let facets: serde_json::Value =
                serde_json::from_str(&super::modrinth_search_facets("", mc, "neoforge", "mod"))
                    .unwrap();
            assert_eq!(facets, serde_json::json!([["project_type:mod"], expected]));
        }
        let relaxed: serde_json::Value =
            serde_json::from_str(&super::modrinth_search_facets("", "1.20.1", "", "mod")).unwrap();
        assert_eq!(relaxed, serde_json::json!([["project_type:mod"]]));
    }

    #[test]
    fn quilt_搜索使用兼容平台并保留_forge_隔离() {
        let facets: serde_json::Value = serde_json::from_str(&super::modrinth_search_facets(
            "1.20.1", "1.20.1", "quilt", "mod",
        ))
        .unwrap();
        assert_eq!(
            facets,
            serde_json::json!([
                ["project_type:mod"],
                ["versions:1.20.1"],
                ["categories:quilt", "categories:fabric"]
            ])
        );
        for (loader, project_type, expected) in [
            ("quilt", "mod", vec!["quilt", "fabric"]),
            ("fabric", "mod", vec!["fabric"]),
            ("forge", "mod", vec!["forge"]),
            ("quilt", "resourcepack", vec!["quilt"]),
        ] {
            let mut requested = Vec::new();
            let found = super::search_curseforge_compatible_loaders(
                loader,
                "1.20.1",
                project_type,
                |candidate| {
                    requested.push(candidate.to_string());
                    Ok(vec![result("cf_1", "appleskin", "AppleSkin", "squeek")])
                },
            )
            .unwrap();
            assert_eq!(requested, expected);
            assert_eq!(found.results.len(), 1);
        }
        let error =
            super::search_curseforge_compatible_loaders("quilt", "1.20.1", "mod", |candidate| {
                Err(format!("{candidate} 请求失败"))
            })
            .err()
            .unwrap();
        assert!(error.contains("quilt 请求失败"));
        assert!(error.contains("fabric 请求失败"));
    }

    fn result(project_id: &str, slug: &str, title: &str, author: &str) -> OnlineModResult {
        let curseforge = project_id.starts_with("cf_");
        OnlineModResult {
            slug: slug.to_string(),
            title: title.to_string(),
            cn_title: String::new(),
            description: String::new(),
            author: author.to_string(),
            downloads: 0,
            icon_url: String::new(),
            project_id: project_id.to_string(),
            mr_url: (!curseforge)
                .then(|| format!("https://modrinth.com/mod/{}", slug))
                .unwrap_or_default(),
            cf_url: curseforge
                .then(|| format!("https://www.curseforge.com/minecraft/mc-mods/{}", slug))
                .unwrap_or_default(),
        }
    }

    #[test]
    fn 跨平台同_slug_标题作者仍保留独立下载入口() {
        let mr = result("mr_project", "same-slug", "Same Mod", "Author A");
        let same = result("cf_1", "same-slug", "Same Mod", "Author A");
        let different = result("cf_2", "same-slug", "Another Mod", "Author B");
        assert!(!is_same_result(&mr, &same));
        assert!(!is_same_result(&mr, &different));

        for entries in [vec![mr.clone(), same.clone()], vec![same, mr]] {
            let mut merged = Vec::new();
            for entry in entries {
                merge_result(&mut merged, entry);
            }
            assert_eq!(merged.len(), 2);
            let mr = merged
                .iter()
                .find(|entry| entry.project_id == "mr_project")
                .unwrap();
            let cf = merged
                .iter()
                .find(|entry| entry.project_id == "cf_1")
                .unwrap();
            assert!(!mr.mr_url.is_empty());
            assert!(mr.cf_url.is_empty());
            assert!(!cf.cf_url.is_empty());
            assert!(cf.mr_url.is_empty());
        }
    }

    #[test]
    fn 同平台项目按_id_去重且补全字段() {
        for project_id in ["mr_project", "cf_1"] {
            let mut merged = Vec::new();
            merge_result(
                &mut merged,
                result(project_id, "old-slug", "Same Mod", "Author"),
            );
            let mut duplicate = result(project_id, "new-slug", "Same Mod", "Author");
            duplicate.cn_title = "中文名称".to_string();
            duplicate.downloads = 100;
            merge_result(&mut merged, duplicate);
            assert_eq!(merged.len(), 1);
            assert_eq!(merged[0].project_id, project_id);
            assert_eq!(merged[0].cn_title, "中文名称");
            assert_eq!(merged[0].downloads, 100);
        }
        assert!(!is_same_result(
            &result("cf_1", "same-slug", "Same Mod", "Author"),
            &result("cf_2", "same-slug", "Same Mod", "Author")
        ));
    }

    #[test]
    fn 网络失败不能伪装成空搜索结果() {
        let failed = finish_search_attempts(Vec::new(), false, vec!["连接超时".to_string()]);
        assert!(failed.err().unwrap().contains("连接超时"));

        let empty_success = finish_search_attempts(Vec::new(), true, Vec::new()).unwrap();
        assert!(empty_success.results.is_empty());
        assert!(empty_success.incomplete.is_none());

        let partial =
            super::search_curseforge_compatible_loaders("quilt", "1.20.1", "mod", |loader| {
                if loader == "quilt" {
                    return Err("连接超时".to_string());
                }
                Ok(vec![result("cf_1", "appleskin", "AppleSkin", "squeek")])
            })
            .unwrap();
        let mut results = Vec::new();
        let mut succeeded = false;
        let mut errors = Vec::new();
        super::append_search_attempt(
            &mut results,
            &mut succeeded,
            &mut errors,
            "精确条件",
            Ok(partial),
        );
        let restored = finish_search_attempts(results, succeeded, errors).unwrap();
        assert_eq!(restored.results.len(), 1);
        assert!(restored.incomplete.unwrap().contains("quilt: 连接超时"));
    }

    #[test]
    fn 新搜索会使旧搜索序号失效() {
        let old = ONLINE_SEARCH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(ensure_search_is_current(old).is_ok());
        let current = ONLINE_SEARCH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(ensure_search_is_current(old).is_err());
        assert!(ensure_search_is_current(current).is_ok());
    }
}
