#[tauri::command]
pub async fn get_forge_versions(mc_version: String) -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
        let http = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(8))
            .user_agent("OAOI-Launcher/1.0")
            .build()
            .map_err(|e| e.to_string())?;

        let mirror_result = fetch_bmcl_versions(&http, &mc_version);
        let official_result = fetch_forge_html_versions(&http, &mc_version);
        merge_forge_source_results(mirror_result, official_result)
            .map_err(|error| format!("获取 Forge {} 版本列表失败: {}", mc_version, error))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn fetch_bmcl_versions(
    http: &reqwest::blocking::Client,
    mc_version: &str,
) -> Result<Vec<String>, String> {
    let url = format!(
        "https://bmclapi2.bangbang93.com/forge/minecraft/{}",
        mc_version
    );
    let resp = http
        .get(&url)
        .send()
        .map_err(|error| format!("请求失败: {}", error))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let json = super::read_loader_json(resp, "Forge")?;
    let arr = json
        .as_array()
        .ok_or_else(|| "响应格式不是版本数组".to_string())?;

    let mut versions = arr
        .iter()
        .filter(|item| has_forge_installer(item))
        .filter_map(|item| {
            let version = item
                .get("version")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let branch = item
                .get("branch")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .trim();
            let version = if branch.is_empty() || version.ends_with(&format!("-{}", branch)) {
                version.to_string()
            } else {
                format!("{}-{}", version, branch)
            };
            normalize_forge_version(mc_version, &version)
        })
        .collect::<Vec<_>>();
    versions.reverse();
    Ok(versions)
}

fn has_forge_installer(item: &serde_json::Value) -> bool {
    item.get("files")
        .and_then(|value| value.as_array())
        .is_some_and(|files| {
            files.iter().any(|file| {
                file.get("category").and_then(|value| value.as_str()) == Some("installer")
                    && file.get("format").and_then(|value| value.as_str()) == Some("jar")
            })
        })
}

fn fetch_forge_html_versions(
    http: &reqwest::blocking::Client,
    mc_version: &str,
) -> Result<Vec<String>, String> {
    let url = format!(
        "https://files.minecraftforge.net/net/minecraftforge/forge/index_{}.html",
        mc_version
    );
    let resp = http
        .get(&url)
        .send()
        .map_err(|error| format!("请求失败: {}", error))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let body = super::read_loader_metadata(resp, "Forge")?;
    let html = String::from_utf8_lossy(&body);

    let prefix = format!("forge-{}-", mc_version);
    Ok(html
        .split(&prefix)
        .filter_map(|part| {
            part.find("-installer.jar")
                .and_then(|end| normalize_forge_version(mc_version, &part[..end]))
        })
        .collect())
}

fn normalize_forge_version(mc_version: &str, value: &str) -> Option<String> {
    let mut version = value.trim();
    if version.is_empty() || version.contains('<') || version.contains('"') || version.contains('/')
    {
        return None;
    }
    if let Some(rest) = version.strip_prefix("forge-") {
        version = rest;
    }
    let full_prefix = format!("{}-", mc_version);
    if let Some(rest) = version.strip_prefix(&full_prefix) {
        return normalize_forge_loader_version(rest);
    }
    if looks_like_other_minecraft_prefix(version) {
        return None;
    }
    normalize_forge_loader_version(version)
}

fn normalize_forge_loader_version(version: &str) -> Option<String> {
    let version = version.trim();
    if version.is_empty() || version.contains('<') || version.contains('"') || version.contains('/')
    {
        None
    } else {
        Some(version.to_string())
    }
}

fn looks_like_other_minecraft_prefix(version: &str) -> bool {
    let Some((head, _)) = version.split_once('-') else {
        return false;
    };
    if !head.starts_with("1.") {
        return false;
    }
    let mut count = 0;
    for part in head.split('.') {
        if part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
            return false;
        }
        count += 1;
    }
    count >= 2
}

fn merge_versions(
    out: &mut Vec<String>,
    seen: &mut std::collections::HashSet<String>,
    versions: Vec<String>,
) {
    for version in versions {
        if seen.insert(version.clone()) {
            out.push(version);
        }
    }
}

fn merge_forge_source_results(
    mirror_result: Result<Vec<String>, String>,
    official_result: Result<Vec<String>, String>,
) -> Result<Vec<String>, String> {
    let mut versions = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut errors = Vec::new();

    for (source_name, result) in [("镜像源", mirror_result), ("官方源", official_result)] {
        match result {
            Ok(source_versions) => merge_versions(&mut versions, &mut seen, source_versions),
            Err(error) => errors.push(format!("{}: {}", source_name, error)),
        }
    }

    // 只有两边都完成查询，空清单才足以确认没有可用版本。
    if versions.is_empty() && !errors.is_empty() {
        Err(errors.join("; "))
    } else {
        Ok(versions)
    }
}

#[cfg(test)]
mod tests {
    use super::{has_forge_installer, merge_forge_source_results};

    #[test]
    fn forge_list_keeps_only_jar_installers() {
        let installer = serde_json::json!({
            "files": [{ "category": "installer", "format": "jar" }]
        });
        let universal = serde_json::json!({
            "files": [{ "category": "universal", "format": "jar" }]
        });
        let zip_installer = serde_json::json!({
            "files": [{ "category": "installer", "format": "zip" }]
        });

        assert!(has_forge_installer(&installer));
        assert!(!has_forge_installer(&universal));
        assert!(!has_forge_installer(&zip_installer));
    }

    #[test]
    fn forge_sources_merge_in_priority_order() {
        let versions = merge_forge_source_results(
            Ok(vec!["47.4.0".to_string(), "47.3.0".to_string()]),
            Ok(vec!["47.4.0".to_string(), "47.2.0".to_string()]),
        )
        .unwrap();

        assert_eq!(versions, ["47.4.0", "47.3.0", "47.2.0"]);
    }

    #[test]
    fn forge_sources_keep_versions_from_one_working_source() {
        let one_source =
            merge_forge_source_results(Err("连接超时".to_string()), Ok(vec!["47.4.0".to_string()]))
                .unwrap();
        assert_eq!(one_source, ["47.4.0"]);

        let error =
            merge_forge_source_results(Err("连接超时".to_string()), Err("HTTP 503".to_string()))
                .unwrap_err();
        assert!(error.contains("镜像源: 连接超时"));
        assert!(error.contains("官方源: HTTP 503"));
    }

    #[test]
    fn forge_empty_results_require_both_sources_to_complete() {
        assert!(merge_forge_source_results(Ok(vec![]), Ok(vec![]))
            .unwrap()
            .is_empty());
        assert!(
            merge_forge_source_results(Ok(vec![]), Err("连接超时".into()))
                .unwrap_err()
                .contains("官方源")
        );
        assert!(
            merge_forge_source_results(Err("HTTP 503".into()), Ok(vec![]))
                .unwrap_err()
                .contains("镜像源")
        );
    }
}
