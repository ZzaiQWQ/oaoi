const FABRIC_META_MIRROR_API: &str = "https://bmclapi2.bangbang93.com/fabric-meta/v2";
const FABRIC_META_OFFICIAL_API: &str = "https://meta.fabricmc.net/v2";
const FABRIC_VERSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum FabricVersions {
    Official(Vec<String>),
    MirrorOnly { versions: Vec<String>, message: String },
}

#[tauri::command]
pub async fn get_fabric_versions(mc_version: String) -> Result<FabricVersions, String> {
    tokio::task::spawn_blocking(move || {
        if !super::release_version_at_least(&mc_version, 14, 0) {
            return Ok(FabricVersions::Official(vec![]));
        }

        let http = reqwest::blocking::Client::builder()
            .https_only(true)
            .timeout(FABRIC_VERSION_TIMEOUT)
            .user_agent("OAOI-Launcher/1.0")
            .build()
            .map_err(|e| e.to_string())?;
        let versions = fetch_fabric_versions_for_game(&http, &mc_version)?;
        if !matches!(&versions, FabricVersions::Official(list) if list.is_empty()) {
            return Ok(versions);
        }

        match fetch_loader_versions_with_fallback(&http, "/versions/loader", "获取 Fabric Loader 列表")? {
            FabricVersions::Official(global_versions) => {
                super::find_compatible_loader(global_versions, "Fabric", |loader, deadline| {
                    probe_fabric_loader(&http, &mc_version, loader, deadline)
                }).map(FabricVersions::Official)
            }
            FabricVersions::MirrorOnly { message, .. } => {
                // 全局镜像列表不表明各版本与当前游戏兼容。
                Ok(FabricVersions::MirrorOnly { versions: vec![], message })
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

fn fetch_fabric_versions_for_game(
    http: &reqwest::blocking::Client,
    mc_version: &str,
) -> Result<FabricVersions, String> {
    let path = format!("/versions/loader/{}", urlencoding::encode(mc_version));
    fetch_loader_versions_with_fallback(http, &path, "获取 Fabric 版本")
}

fn fetch_loader_versions_at_url(
    http: &reqwest::blocking::Client,
    url: &str,
    error_context: &str,
) -> Result<Vec<String>, String> {
    let resp = http
        .get(url)
        .timeout(FABRIC_VERSION_TIMEOUT)
        .send()
        .map_err(|e| format!("{}失败: {}", error_context, e))?;
    if !response_is_from_source(&resp, url) {
        return Err(format!("{}失败: 版本列表跳转到了其他来源", error_context));
    }
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(vec![]);
    }
    let resp = resp
        .error_for_status()
        .map_err(|e| format!("{}失败: {}", error_context, e))?;
    let json = super::read_loader_json(resp, "Fabric")?;
    parse_loader_versions(&json)
}

fn fabric_meta_urls(path: &str) -> [String; 2] {
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{}", path)
    };
    [
        format!("{}{}", FABRIC_META_MIRROR_API, path),
        format!("{}{}", FABRIC_META_OFFICIAL_API, path),
    ]
}

fn fetch_loader_versions_with_fallback(
    http: &reqwest::blocking::Client,
    path: &str,
    error_context: &str,
) -> Result<FabricVersions, String> {
    let [mirror, official] = fabric_meta_urls(path);
    let fetch = |url: &str| fetch_loader_versions_at_url(http, url, error_context);
    // 只允许从官方取得可安装的配置。镜像清单仅用于展示和重试提示。
    prefer_official_loader_list(|| fetch(&official), || fetch(&mirror))
}

fn prefer_official_loader_list(
    official: impl FnOnce() -> Result<Vec<String>, String>,
    mirror: impl FnOnce() -> Result<Vec<String>, String>,
) -> Result<FabricVersions, String> {
    match official() {
        Ok(versions) => Ok(FabricVersions::Official(versions)),
        Err(official_error) => match mirror() {
            Ok(versions) if !versions.is_empty() => Ok(FabricVersions::MirrorOnly {
                versions,
                message: "Fabric 官方配置暂不可用，当前版本列表来自镜像。请稍后重试。".into(),
            }),
            Ok(_) => Err(official_error),
            Err(mirror_error) => Err(format!("官方：{official_error}。镜像：{mirror_error}")),
        },
    }
}

fn probe_fabric_loader(
    http: &reqwest::blocking::Client,
    mc_version: &str,
    loader_version: &str,
    deadline: std::time::Instant,
) -> Result<bool, String> {
    let path = format!(
        "/versions/loader/{}/{}/profile/json",
        urlencoding::encode(mc_version),
        urlencoding::encode(loader_version)
    );
    let [_, official] = fabric_meta_urls(&path);
    fabric_profile_exists(http, &official, mc_version, loader_version, deadline)
}

fn fabric_profile_exists(
    http: &reqwest::blocking::Client,
    url: &str,
    mc_version: &str,
    loader_version: &str,
    deadline: std::time::Instant,
) -> Result<bool, String> {
    use std::io::Read;

    let timeout = super::compatibility_probe_timeout(deadline, "Fabric")?;
    let resp = http
        .get(url)
        .timeout(timeout)
        .send()
        .map_err(|error| format!("获取 Fabric 配置失败: {error}"))?;
    if !response_is_from_source(&resp, url) {
        return Err("Fabric 官方配置跳转到了其他来源".into());
    }
    match resp.status() {
            reqwest::StatusCode::NOT_FOUND => return Ok(false),
            reqwest::StatusCode::BAD_REQUEST => {
                // Fabric 官方会用特定的 400 响应报告 Loader 或游戏映射尚不存在。
                let mut detail = String::new();
                resp.take(1024)
                    .read_to_string(&mut detail)
                    .map_err(|error| format!("读取 Fabric 配置错误信息失败: {error}"))?;
                if fabric_profile_marked_unsupported(&detail, mc_version, loader_version) {
                    return Ok(false);
                }
                return Err("获取 Fabric 配置失败: 400 Bad Request".to_string());
            }
            _ => {}
    }
    let resp = resp
        .error_for_status()
        .map_err(|error| format!("获取 Fabric 配置失败: {error}"))?;
    let profile = super::read_loader_json(resp, "Fabric")?;
    crate::installer::fabric::validate_loader_profile(&profile, mc_version, loader_version)?;
    Ok(true)
}

fn fabric_profile_marked_unsupported(detail: &str, mc_version: &str, loader_version: &str) -> bool {
    let detail = detail.trim();
    detail.strip_prefix("no loader version found for ") == Some(loader_version)
        || detail.strip_prefix("no mappings version found for ") == Some(mc_version)
}

fn response_is_from_source(response: &reqwest::blocking::Response, source: &str) -> bool {
    reqwest::Url::parse(source).is_ok_and(|url| url.origin() == response.url().origin())
}

fn parse_loader_versions(json: &serde_json::Value) -> Result<Vec<String>, String> {
    let arr = json
        .as_array()
        .ok_or_else(|| "Fabric 版本响应格式错误".to_string())?;
    arr.iter()
        .map(|item| {
            item.get("loader")
                .and_then(|loader| loader.get("version"))
                .or_else(|| item.get("version"))
                .and_then(|value| value.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| "Fabric 版本响应中包含无效的 Loader 版本".to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{fabric_meta_urls, fabric_profile_marked_unsupported, parse_loader_versions};
    use crate::installer::fabric::validate_loader_profile;

    #[test]
    fn fabric配置镜像与官方地址保持固定() {
        let urls = fabric_meta_urls("/versions/loader/1.21.1");
        assert_eq!(
            urls[0],
            "https://bmclapi2.bangbang93.com/fabric-meta/v2/versions/loader/1.21.1"
        );
        assert_eq!(
            urls[1],
            "https://meta.fabricmc.net/v2/versions/loader/1.21.1"
        );
    }

    #[test]
    fn fabric官方版本优先并在请求失败时复用可用镜像() {
        use super::{prefer_official_loader_list, FabricVersions};
        let versions = prefer_official_loader_list(
            || Ok(vec!["0.18.1".into()]),
            || panic!("官方新版本可用时无需查询滞后的镜像"),
        ).unwrap();
        assert_eq!(versions, FabricVersions::Official(vec!["0.18.1".into()]));
        let versions = prefer_official_loader_list(
            || Err("官方暂不可用".into()),
            || Ok(vec!["0.18.0".into()]),
        ).unwrap();
        let payload = serde_json::to_value(versions).unwrap();
        assert_eq!(payload["versions"], serde_json::json!(["0.18.0"]));
        assert!(payload["message"].as_str().unwrap().contains("官方配置暂不可用"));
        assert_eq!(
            prefer_official_loader_list(|| Err("官方暂不可用".into()), || Ok(vec![])),
            Err("官方暂不可用".to_string()),
        );
    }

    #[test]
    fn fabric版本响应兼容两种官方结构() {
        let nested = serde_json::json!([{"loader": {"version": "0.16.14"}}]);
        let flat = serde_json::json!([{"version": "0.16.13"}]);
        assert_eq!(parse_loader_versions(&nested).unwrap(), ["0.16.14"]);
        assert_eq!(parse_loader_versions(&flat).unwrap(), ["0.16.13"]);
        assert!(parse_loader_versions(&serde_json::json!([{}])).is_err());
    }

    #[test]
    fn fabric兼容探测要求游戏与加载器匹配() {
        let profile = serde_json::json!({
            "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
            "inheritsFrom": "1.21.1",
            "libraries": [{"name": "net.fabricmc:fabric-loader:0.16.14"}]
        });
        assert!(validate_loader_profile(&profile, "1.21.1", "0.16.14").is_ok());
        assert!(validate_loader_profile(&profile, "1.21", "0.16.14").is_err());
        assert!(validate_loader_profile(&profile, "1.21.1", "0.16.13").is_err());
    }

    #[test]
    fn fabric只认可匹配当前查询的明确不支持响应() {
        for detail in [
            "no loader version found for 0.16.14",
            "no mappings version found for 1.21.1",
        ] {
            assert!(fabric_profile_marked_unsupported(
                detail, "1.21.1", "0.16.14"
            ));
        }
        for detail in ["invalid request", "no mappings version found for 1.21.2"] {
            assert!(!fabric_profile_marked_unsupported(
                detail, "1.21.1", "0.16.14"
            ));
        }
    }
}
