use crate::installer::quilt::{validate_loader_profile, QUILT_META_API};
use std::time::Duration;

const QUILT_METADATA_TIMEOUT: Duration = Duration::from_secs(10);

#[tauri::command]
pub async fn get_quilt_versions(mc_version: String) -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
        if !super::release_version_at_least(&mc_version, 14, 0) {
            return Ok(vec![]);
        }

        let redirects = reqwest::redirect::Policy::default();
        let http = reqwest::blocking::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt
                    .previous()
                    .first()
                    .is_some_and(|url| url.origin() != attempt.url().origin())
                {
                    return attempt.error("Quilt 版本清单无法重定向到其他站点");
                }
                redirects.redirect(attempt)
            }))
            .user_agent("OAOI-Launcher/1.0")
            .build()
            .map_err(|e| e.to_string())?;
        let url = format!(
            "{QUILT_META_API}/versions/loader/{}",
            urlencoding::encode(&mc_version)
        );
        let versions = fetch_loader_versions(&http, &url, true)?;
        if !versions.is_empty() {
            return Ok(versions);
        }

        let url = format!("{QUILT_META_API}/versions/loader");
        let global_versions = fetch_loader_versions(&http, &url, false)?;
        super::find_compatible_loader(global_versions, "Quilt", |loader, deadline| {
            let url = format!(
                "{QUILT_META_API}/versions/loader/{}/{}/profile/json",
                urlencoding::encode(&mc_version),
                urlencoding::encode(loader)
            );
            let timeout = super::compatibility_probe_timeout(deadline, "Quilt")?;
            let Some(profile) = fetch_quilt_metadata(&http, &url, true, timeout)? else {
                return Ok(false);
            };
            validate_loader_profile(&profile, &mc_version, loader)?;
            Ok(true)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

fn fetch_loader_versions(
    http: &reqwest::blocking::Client,
    url: &str,
    no_version_on_404: bool,
) -> Result<Vec<String>, String> {
    match fetch_quilt_metadata(http, url, no_version_on_404, QUILT_METADATA_TIMEOUT)? {
        Some(json) => parse_loader_versions(&json),
        None => Ok(vec![]),
    }
}

fn fetch_quilt_metadata(
    http: &reqwest::blocking::Client,
    url: &str,
    missing_on_404: bool,
    timeout: Duration,
) -> Result<Option<serde_json::Value>, String> {
    let response = http
        .get(url)
        .timeout(timeout)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .map_err(|error| format!("获取 Quilt 元数据失败: {error}"))?;
    if missing_on_404 && response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response
        .error_for_status()
        .map_err(|error| format!("获取 Quilt 元数据失败: {error}"))?;
    super::read_loader_json(response, "Quilt").map(Some)
}

fn parse_loader_versions(json: &serde_json::Value) -> Result<Vec<String>, String> {
    let arr = json
        .as_array()
        .ok_or_else(|| "Quilt 版本响应格式错误".to_string())?;
    arr.iter()
        .map(|item| {
            item.get("loader")
                .and_then(|loader| loader.get("version"))
                .or_else(|| item.get("version"))
                .and_then(|value| value.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| "Quilt 版本响应中包含无效的 Loader 版本".to_string())
        })
        .collect()
}
