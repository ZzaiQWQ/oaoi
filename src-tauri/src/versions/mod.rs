pub mod fabric;
pub mod forge;
pub mod neoforge;
pub mod quilt;

use std::time::{Duration, Instant};

const MAX_COMPATIBILITY_PROBES: usize = 256;
const COMPATIBILITY_PROBE_BUDGET: Duration = Duration::from_secs(20);
const COMPATIBILITY_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

const MAX_LOADER_METADATA_BYTES: u64 = 4 * 1024 * 1024;

fn read_loader_metadata(body: impl std::io::Read, loader: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    // 以实际读出的字节为准，分块传输和解压后的响应同样受限。
    let mut bytes = Vec::new();
    body.take(MAX_LOADER_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取 {loader} 元数据失败: {error}"))?;
    if bytes.len() as u64 > MAX_LOADER_METADATA_BYTES {
        return Err(format!("{loader} 元数据超出大小限制"));
    }
    Ok(bytes)
}

fn read_loader_json(body: impl std::io::Read, loader: &str) -> Result<serde_json::Value, String> {
    serde_json::from_slice(&read_loader_metadata(body, loader)?)
        .map_err(|error| format!("解析 {loader} 元数据失败: {error}"))
}

fn compatibility_probe_timeout(deadline: Instant, loader_name: &str) -> Result<Duration, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!("{loader_name} 兼容性检查超时，请重试"));
    }
    Ok(remaining.min(COMPATIBILITY_REQUEST_TIMEOUT))
}

fn find_compatible_loader(
    versions: Vec<String>,
    loader_name: &str,
    mut probe: impl FnMut(&str, Instant) -> Result<bool, String>,
) -> Result<Vec<String>, String> {
    if versions.is_empty() {
        return Err(format!("{loader_name} Loader 版本清单为空，请重试"));
    }
    let deadline = Instant::now() + COMPATIBILITY_PROBE_BUDGET;
    let mut seen = std::collections::HashSet::new();
    let mut first_error = None;
    for loader in &versions {
        if !seen.insert(loader) {
            continue;
        }
        if seen.len() > MAX_COMPATIBILITY_PROBES {
            return Err(format!("{loader_name} 兼容性检查未完成，请重试"));
        }
        compatibility_probe_timeout(deadline, loader_name)?;
        match probe(loader, deadline) {
            Ok(true) => return Ok(vec![loader.clone()]),
            Ok(false) => {}
            Err(error) => {
                // 保留未确认的结果，同时继续查找其他可用的 Loader。
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(format!("{loader_name} 兼容性检查失败，请重试：{error}")),
        None => Ok(vec![]),
    }
}

// 预发布/RC 版本要按前面的数字版本判断，避免新版本因为后缀被误判成不支持。
pub fn release_version_at_least(mc_version: &str, min_minor: u32, min_patch: u32) -> bool {
    if is_modern_snapshot(mc_version) {
        return true;
    }

    let mut parts = mc_version.split('.');
    let major = parts.next().and_then(parse_leading_number);
    let minor = parts.next().and_then(parse_leading_number);
    let patch = parts.next().and_then(parse_leading_number).unwrap_or(0);
    let (Some(major), Some(minor)) = (major, minor) else {
        return false;
    };
    if major != 1 {
        return major > 1;
    }
    minor > min_minor || (minor == min_minor && patch >= min_patch)
}

fn parse_leading_number(value: &str) -> Option<u32> {
    let digits: String = value.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u32>().ok()
    }
}

fn is_modern_snapshot(mc_version: &str) -> bool {
    let chars: Vec<char> = mc_version.trim().chars().collect();
    chars.len() == 6
        && chars[0].is_ascii_digit()
        && chars[1].is_ascii_digit()
        && chars[2] == 'w'
        && chars[3].is_ascii_digit()
        && chars[4].is_ascii_digit()
        && chars[5].is_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::{find_compatible_loader, MAX_COMPATIBILITY_PROBES};

    #[test]
    fn 版本清单读取允许恰好到上限并拒绝多一个字节() {
        use std::io::Read;
        let cap = super::MAX_LOADER_METADATA_BYTES;
        assert_eq!(super::read_loader_metadata(std::io::repeat(0).take(cap), "Forge").unwrap().len() as u64, cap);
        assert!(super::read_loader_metadata(std::io::repeat(0).take(cap + 1), "Fabric").is_err());
    }

    #[test]
    fn 兼容性检查保留错误但优先返回已确认版本() {
        let versions = vec!["0.1".to_string(), "0.2".to_string()];
        let timeout = "元数据读取超时".to_string();
        assert_eq!(
            find_compatible_loader(versions.clone(), "Fabric", |loader, _| {
                if loader == "0.1" {
                    Err(timeout.clone())
                } else {
                    Ok(true)
                }
            })
            .unwrap(),
            ["0.2"]
        );
        assert!(
            find_compatible_loader(versions.clone(), "Quilt", |_, _| Err(timeout.clone()))
                .unwrap_err()
                .contains(&timeout)
        );
        assert!(find_compatible_loader(versions, "Quilt", |_, _| Ok(false))
            .unwrap()
            .is_empty());
        let long_catalogue = (0..=MAX_COMPATIBILITY_PROBES)
            .map(|i| i.to_string())
            .collect();
        assert!(find_compatible_loader(long_catalogue, "Fabric", |_, _| Ok(false)).is_err());
    }
}
