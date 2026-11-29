//! 按 URL 的 scheme、host 和 port 分别记录下载源冷却。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct SourceCooldownSnapshot {
    pub key: String,
    pub remaining: Duration,
    pub reason: String,
}

#[derive(Clone, Debug)]
struct SourceCooldownEntry {
    until: Instant,
    reason: String,
}

#[derive(Debug, Default)]
pub struct SourceCooldowns {
    state: Mutex<CooldownState>,
}

#[derive(Debug, Default)]
struct CooldownState {
    entries: HashMap<String, SourceCooldownEntry>,
    requests: HashMap<String, SourceCooldownEntry>,
    // 同一入口的不同文件可能跳往不同 CDN，别名按实际请求记录。
    aliases: HashMap<String, String>,
}

/// 正式运行时共享同一份源冷却状态，避免不同下载阶段反复撞击已限流的源。
pub fn process_source_cooldowns() -> Arc<SourceCooldowns> {
    static COOLDOWNS: OnceLock<Arc<SourceCooldowns>> = OnceLock::new();
    COOLDOWNS
        .get_or_init(|| Arc::new(SourceCooldowns::default()))
        .clone()
}

impl SourceCooldowns {
    pub fn remaining_for_url(&self, url: &str) -> Option<SourceCooldownSnapshot> {
        let key = source_key(url);
        let request = request_key(url);
        let state = self.state.lock().ok()?;
        let now = Instant::now();
        // 入口自身和重定向目标都可能限流，任一仍冷却时都不能提前重试。
        let (key, entry) = std::iter::once(&key)
            .chain(state.aliases.get(&request))
            .filter_map(|key| Some((key, state.entries.get(key)?)))
            .chain(state.requests.get(&request).map(|entry| (&key, entry)))
            .filter(|(_, entry)| entry.until > now)
            .max_by_key(|(_, entry)| entry.until)?;
        Some(SourceCooldownSnapshot {
            key: key.clone(),
            remaining: entry.until.saturating_duration_since(now),
            reason: entry.reason.clone(),
        })
    }

    pub fn mark_url(
        &self,
        url: &str,
        reason: impl Into<String>,
        duration: Duration,
    ) -> SourceCooldownSnapshot {
        self.mark(url, reason.into(), duration, false)
    }

    pub(crate) fn mark_request(
        &self,
        url: &str,
        reason: impl Into<String>,
        duration: Duration,
    ) -> SourceCooldownSnapshot {
        self.mark(url, reason.into(), duration, true)
    }

    fn mark(
        &self,
        url: &str,
        reason: String,
        duration: Duration,
        request_only: bool,
    ) -> SourceCooldownSnapshot {
        let key = source_key(url);
        let now = Instant::now();
        let until = now.checked_add(duration).unwrap_or(now);
        let mut remaining = until.saturating_duration_since(now);
        if let Ok(mut state) = self.state.lock() {
            let CooldownState {
                entries,
                requests,
                aliases,
            } = &mut *state;
            entries.retain(|_, entry| entry.until > now);
            requests.retain(|_, entry| entry.until > now);
            aliases.retain(|_, key| entries.contains_key(key));
            let entry = if request_only {
                requests.entry(request_key(url))
            } else {
                entries.entry(key.clone())
            };
            let entry = entry
                .and_modify(|entry| {
                    if entry.until < until {
                        entry.until = until;
                    }
                    entry.reason = reason.clone();
                })
                .or_insert_with(|| SourceCooldownEntry {
                    until,
                    reason: reason.clone(),
                });
            remaining = entry.until.saturating_duration_since(now);
        }

        SourceCooldownSnapshot {
            key,
            remaining,
            reason,
        }
    }

    pub fn mark_alias(&self, alias_url: &str, target_url: &str) {
        let target_key = source_key(target_url);
        if source_key(alias_url) == target_key {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            if state.entries.contains_key(&target_key) {
                state.aliases.insert(request_key(alias_url), target_key);
            }
        }
    }
}

fn request_key(value: &str) -> String {
    match url::Url::parse(value.trim()) {
        Ok(mut url) => {
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => value.trim().to_string(),
    }
}

pub fn source_key(url: &str) -> String {
    match url::Url::parse(url.trim()) {
        Ok(parsed) => {
            let scheme = parsed.scheme();
            let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
            match parsed.port() {
                Some(port) => format!("{scheme}://{host}:{port}"),
                None => format!("{scheme}://{host}"),
            }
        }
        Err(_) => url.trim().to_ascii_lowercase(),
    }
}

pub fn is_source_pressure_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    error.contains("下载过慢")
        || error.contains("下载卡住")
        || error.contains("请求超时")
        || error.contains("超时")
        || lower.contains("too slow")
        || lower.contains("stalled")
        || lower.contains("no progress")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("deadline")
        || lower.contains("connection reset")
        || lower.contains("connection closed")
        || has_http_status(&lower, 408)
        || has_http_status(&lower, 429)
        || has_http_status(&lower, 500)
        || has_http_status(&lower, 502)
        || has_http_status(&lower, 503)
        || has_http_status(&lower, 504)
        || has_http_status(&lower, 522)
}

fn has_http_status(error: &str, expected: u16) -> bool {
    for marker in ["http status ", "http "] {
        let mut remaining = error;
        while let Some(offset) = remaining.find(marker) {
            let value = &remaining[offset + marker.len()..];
            let digits = value
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect::<String>();
            if digits.parse::<u16>().ok() == Some(expected) {
                return true;
            }
            remaining = value.get(digits.len()..).unwrap_or_default();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_cooldowns_share_one_instance() {
        let first = process_source_cooldowns();
        let second = process_source_cooldowns();

        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn 重定向冷却只影响对应请求并保留入口自身冷却() {
        let cooldowns = SourceCooldowns::default();
        let blocked = "https://entry.invalid/files/one";
        let sibling = "https://entry.invalid/files/two";
        let target = "https://cdn-a.invalid/files/one";
        cooldowns.mark_url(target, "CDN 限流", Duration::from_secs(5));
        cooldowns.mark_alias(blocked, target);
        assert_eq!(
            cooldowns.remaining_for_url(blocked).unwrap().key,
            source_key(target)
        );
        assert!(cooldowns.remaining_for_url(sibling).is_none());
        cooldowns.mark_url(sibling, "入口限流", Duration::from_secs(10));
        assert_eq!(
            cooldowns.remaining_for_url(blocked).unwrap().key,
            source_key(sibling)
        );
    }

    #[test]
    fn 未确认失败源时只冷却当前请求() {
        let cooldowns = SourceCooldowns::default();
        let one = "https://entry.invalid/files/one";
        let two = "https://entry.invalid/files/two";
        cooldowns.mark_request(one, "跳转后未收到响应", Duration::from_secs(10));
        assert!(cooldowns.remaining_for_url(one).is_some());
        assert!(cooldowns.remaining_for_url(two).is_none());
    }

    #[test]
    fn pressure_status_requires_http_status_context() {
        assert!(is_source_pressure_error(
            "http status 429 Too Many Requests"
        ));
        assert!(is_source_pressure_error(
            "mirror HTTP 429 Too Many Requests"
        ));
        assert!(is_source_pressure_error(
            "http status 500 Internal Server Error"
        ));
        assert!(is_source_pressure_error("http status 502 Bad Gateway"));
        assert!(is_source_pressure_error("http status 504 Gateway Timeout"));
        assert!(!is_source_pressure_error(
            "sha1 mismatch: expected abc429def, got 001122"
        ));
        assert!(!is_source_pressure_error(
            "https://example.invalid/files/429/archive.jar"
        ));
    }
}
