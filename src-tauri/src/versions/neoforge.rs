const NEOFORGE_API: &str =
    "https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/neoforge";
const LEGACY_FORGE_API: &str =
    "https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/forge";

#[tauri::command]
pub async fn get_neoforge_versions(mc_version: String) -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
        load_neoforge_versions(&mc_version, |url| {
            let http = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .user_agent("OAOI-Launcher/1.0")
                .build()
                .map_err(|e| e.to_string())?;
            fetch_versions(&http, url)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

fn load_neoforge_versions(
    mc_version: &str,
    mut fetch: impl FnMut(&str) -> Result<Vec<String>, String>,
) -> Result<Vec<String>, String> {
    if !super::release_version_at_least(mc_version, 20, 1) {
        return Ok(vec![]);
    }

    // 1.20.1 使用 Forge 制品，仅查询对应的 Maven 接口。
    let legacy = mc_version == "1.20.1";
    let prerelease = if legacy {
        false
    } else {
        let Some((_, marker)) = neoforge_version_pattern(mc_version) else {
            return Ok(vec![]);
        };
        marker.is_some()
    };
    let url = if legacy {
        LEGACY_FORGE_API
    } else {
        NEOFORGE_API
    };
    let matching: Vec<String> = fetch(url)?
        .into_iter()
        .filter(|version| {
            let matches = if legacy {
                version.starts_with("1.20.1-")
            } else {
                neoforge_version_matches(mc_version, version)
            };
            matches && (prerelease || !version.contains("alpha"))
        })
        .collect();
    if prerelease {
        return Ok(matching.into_iter().rev().collect());
    }
    let stable: Vec<String> = matching
        .iter()
        .filter(|v| !v.contains("beta"))
        .cloned()
        .collect();

    let mut versions = if stable.is_empty() { matching } else { stable };
    versions.reverse();
    Ok(versions)
}

fn fetch_versions(http: &reqwest::blocking::Client, url: &str) -> Result<Vec<String>, String> {
    let resp = http
        .get(url)
        .send()
        .map_err(|e| format!("获取 NeoForge 版本失败: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("获取 NeoForge 版本失败: HTTP {}", resp.status()));
    }

    let json = super::read_loader_json(resp, "NeoForge")?;
    let versions = json["versions"].as_array().ok_or("格式错误")?;

    Ok(versions
        .iter()
        .filter_map(|v| v.as_str())
        .map(|v| v.to_string())
        .collect())
}

fn neoforge_prerelease_number(marker: &str) -> Option<&str> {
    marker
        .strip_prefix("snapshot-")
        .or_else(|| marker.strip_prefix("pre-"))
}

fn neoforge_version_pattern(mc_version: &str) -> Option<(String, Option<&str>)> {
    let (release, marker) = mc_version
        .split_once('-')
        .map_or((mc_version, None), |(release, marker)| {
            (release, Some(marker))
        });
    if marker.is_some_and(|marker| {
        !neoforge_prerelease_number(marker).is_some_and(|number| {
            number.bytes().all(|byte| byte.is_ascii_digit())
                && number.parse::<u32>().is_ok_and(|value| value > 0)
        })
    }) {
        return None;
    }
    Some((neoforge_prefix(release)?, marker))
}

pub(crate) fn neoforge_version_matches(mc_version: &str, version: &str) -> bool {
    let Some((prefix, marker)) = neoforge_version_pattern(mc_version) else {
        return false;
    };
    let (release, metadata) = version
        .split_once('+')
        .map_or((version, None), |(release, metadata)| {
            (release, Some(metadata))
        });
    // 快照和预发布版由 Maven 构建后缀区分，类型与编号都必须和游戏版本一致。
    release
        .strip_prefix(&prefix)
        .is_some_and(|tail| tail.starts_with(|ch: char| ch.is_ascii_digit()))
        && metadata.filter(|suffix| neoforge_prerelease_number(suffix).is_some()) == marker
}

fn neoforge_prefix(mc_version: &str) -> Option<String> {
    let mut parts = mc_version.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch: u32 = match parts.next() {
        Some(part) => part.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }

    // 26.x 的制品保留完整 MC 版本，省略的补丁号必须按 0 匹配。
    match major {
        1 => Some(format!("{minor}.{patch}.")),
        2.. => Some(format!("{major}.{minor}.{patch}.")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn legacy_required_api_failure_is_returned_without_modern_fallback() {
        let mut urls = Vec::new();
        let result = load_neoforge_versions("1.20.1", |url| {
            urls.push(url.to_owned());
            if url == LEGACY_FORGE_API {
                Err("获取 NeoForge 版本失败: HTTP 503".to_owned())
            } else {
                Ok(vec![])
            }
        });

        assert_eq!(result.unwrap_err(), "获取 NeoForge 版本失败: HTTP 503");
        assert_eq!(urls, [LEGACY_FORGE_API]);
    }

    #[test]
    fn legacy_versions_use_only_legacy_artifact_and_prefer_stable() {
        let mut urls = Vec::new();
        let versions = load_neoforge_versions("1.20.1", |url| {
            urls.push(url.to_owned());
            Ok(strings(&[
                "1.20.1-47.1.80",
                "1.20.1-47.1.90-beta",
                "1.20.2-48.0.1",
                "1.20.1-47.1.100-alpha",
                "1.20.1-47.1.106",
            ]))
        })
        .unwrap();

        assert_eq!(urls, [LEGACY_FORGE_API]);
        assert_eq!(versions, ["1.20.1-47.1.106", "1.20.1-47.1.80"]);
    }

    #[test]
    fn modern_versions_use_only_modern_artifact_and_prefer_stable() {
        let mut urls = Vec::new();
        let versions = load_neoforge_versions("1.21.1", |url| {
            urls.push(url.to_owned());
            Ok(strings(&[
                "21.1.1",
                "21.1.2-beta",
                "21.10.1",
                "21.1.3-alpha",
                "21.1.4",
            ]))
        })
        .unwrap();

        assert_eq!(urls, [NEOFORGE_API]);
        assert_eq!(versions, ["21.1.4", "21.1.1"]);
    }

    #[test]
    fn modern_required_api_failure_is_returned() {
        let mut urls = Vec::new();
        let result = load_neoforge_versions("1.20.2", |url| {
            urls.push(url.to_owned());
            Err("获取 NeoForge 版本失败: 请求超时".to_owned())
        });

        assert_eq!(result.unwrap_err(), "获取 NeoForge 版本失败: 请求超时");
        assert_eq!(urls, [NEOFORGE_API]);
    }

    #[test]
    fn beta_versions_remain_available_when_no_stable_version_exists() {
        for (mc_version, url, prefix) in [
            ("1.20.1", LEGACY_FORGE_API, "1.20.1-47.1."),
            ("1.21.1", NEOFORGE_API, "21.1."),
        ] {
            let versions = load_neoforge_versions(mc_version, |requested_url| {
                assert_eq!(requested_url, url);
                Ok(vec![
                    format!("{}1-beta", prefix),
                    format!("{}2-alpha", prefix),
                    format!("{}3-beta", prefix),
                ])
            })
            .unwrap();

            assert_eq!(
                versions,
                [format!("{}3-beta", prefix), format!("{}1-beta", prefix)]
            );
        }
    }

    #[test]
    fn successful_empty_or_unrelated_responses_return_empty_versions() {
        for (mc_version, expected_url) in [("1.20.1", LEGACY_FORGE_API), ("1.21.1", NEOFORGE_API)] {
            for response in [vec![], strings(&["1.19.4-45.1.0", "20.2.86"])] {
                let mut calls = 0;
                let versions = load_neoforge_versions(mc_version, |url| {
                    calls += 1;
                    assert_eq!(url, expected_url);
                    Ok(response.clone())
                })
                .unwrap();

                assert!(versions.is_empty());
                assert_eq!(calls, 1);
            }
        }
    }

    #[test]
    fn unsupported_versions_do_not_request_any_artifact() {
        for mc_version in ["1.19.4", "1.20", "1.20.0", "invalid"] {
            let versions = load_neoforge_versions(mc_version, |_| {
                panic!("不支持的 Minecraft 版本不应请求 NeoForge 接口")
            })
            .unwrap();

            assert!(versions.is_empty());
        }
    }

    #[test]
    fn 快照和预发布只选择具有相同构建后缀的制品() {
        let choices = [
            "26.1.0.0-alpha.5+snapshot-1",
            "26.1.0.0-alpha.6+snapshot-2",
            "26.1.0.0-beta+snapshot-3",
            "26.1.0.20",
            "26.1.0.0-alpha.15+pre-3",
            "26.1.0.0-alpha.16+pre-4",
            "26.1.1.0-alpha.1+pre-3",
        ];
        let versions = load_neoforge_versions("26.1-snapshot-2", |url| {
            assert_eq!(url, NEOFORGE_API);
            Ok(strings(&choices))
        })
        .unwrap();
        assert_eq!(versions, [choices[1]]);
        let prerelease = load_neoforge_versions("26.1-pre-3", |_| Ok(strings(&choices))).unwrap();
        assert_eq!(prerelease, [choices[4]]);
        let release = load_neoforge_versions("26.1", |_| Ok(strings(&choices))).unwrap();
        assert_eq!(release, [choices[3]]);
    }

    #[test]
    fn modern_prefixes_keep_minor_patch_and_new_major_mapping() {
        for (mc_version, expected_prefix) in [
            ("1.20.2", "20.2."),
            ("1.21", "21.0."),
            ("1.21.1", "21.1."),
            ("26.1", "26.1.0."),
            ("26.2", "26.2.0."),
            ("26.1.1", "26.1.1."),
        ] {
            let expected_version = format!("{}10", expected_prefix);
            let versions = load_neoforge_versions(mc_version, |url| {
                assert_eq!(url, NEOFORGE_API);
                Ok(vec![
                    expected_version.clone(),
                    "26.1.2.6-beta".to_string(),
                    "26.2.1.6-beta".to_string(),
                ])
            })
            .unwrap();

            assert_eq!(versions, [expected_version]);
        }
    }
}
