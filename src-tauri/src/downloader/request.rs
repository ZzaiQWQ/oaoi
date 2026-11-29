//! 每个请求按既定顺序尝试候选下载地址。

use reqwest::{Method, Url};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

fn is_standard_https_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
}

pub(crate) fn is_platform_cdn_url(url: &Url) -> bool {
    is_standard_https_url(url)
        && url.host_str().is_some_and(|host| {
            host == "cdn.modrinth.com" || host == "forgecdn.net" || host.ends_with(".forgecdn.net")
        })
}

pub(crate) fn is_mrpack_manifest_url(url: &Url) -> bool {
    is_standard_https_url(url)
        && matches!(
            url.host_str(),
            Some("cdn.modrinth.com" | "github.com" | "raw.githubusercontent.com" | "gitlab.com")
        )
}

pub(crate) fn is_modpack_download_url(url: &Url) -> bool {
    is_mrpack_manifest_url(url)
        || is_platform_cdn_url(url)
        || (is_standard_https_url(url)
            && matches!(
                url.host_str(),
                Some(
                    "mod.mcimirror.top"
                        | "release-assets.githubusercontent.com"
                        | "objects.githubusercontent.com"
                        | "github-releases.githubusercontent.com"
                        | "media.githubusercontent.com"
                )
            ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DownloadSourcePolicy {
    General,
    PlatformCdn,
    Modpack,
}

impl DownloadSourcePolicy {
    pub(super) fn allows(self, url: &Url) -> bool {
        match self {
            Self::General => true,
            Self::PlatformCdn => is_platform_cdn_url(url),
            Self::Modpack => is_modpack_download_url(url),
        }
    }
}

#[derive(Debug)]
pub(crate) struct DownloadByteBudget {
    limit: u64,
    reserved: AtomicU64,
}

impl DownloadByteBudget {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            limit,
            reserved: AtomicU64::new(0),
        }
    }

    fn reserve(&self, bytes: u64) -> Result<(), String> {
        self.reserved
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |reserved| {
                reserved
                    .checked_add(bytes)
                    .filter(|total| *total <= self.limit)
            })
            .map(|_| ())
            .map_err(|reserved| {
                format!(
                    "批量下载超过剩余容量，新增所需 {bytes} 字节，剩余 {} 字节",
                    self.limit - reserved
                )
            })
    }
}

pub(crate) struct DownloadByteReservation<'a> {
    request: &'a DownloadRequest,
    bytes: u64,
}

impl DownloadByteReservation<'_> {
    pub(crate) fn reserve(&mut self, bytes: u64) -> Result<(), String> {
        self.request.check_size_limit(bytes)?;
        if let Some(budget) = self.request.byte_budget.as_deref() {
            if bytes > self.bytes {
                budget.reserve(bytes - self.bytes)?;
                self.bytes = bytes;
            }
        }
        Ok(())
    }

    pub(crate) fn commit(mut self) {
        // 已发布的文件继续占用整批额度，只有被清理的临时文件才返还额度。
        self.bytes = 0;
    }
}

impl Drop for DownloadByteReservation<'_> {
    fn drop(&mut self) {
        if self.bytes > 0 {
            if let Some(budget) = self.request.byte_budget.as_deref() {
                budget.reserved.fetch_sub(self.bytes, Ordering::Relaxed);
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DownloadProtocol {
    Http,
    Future(String),
}

#[derive(Clone, Debug)]
pub struct DownloadCandidate {
    pub url: String,
    pub label: Option<String>,
}

impl DownloadCandidate {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            label: None,
        }
    }

    pub fn labeled(url: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            label: Some(label.into()),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct CandidateRetry {
    pub attempts: usize,
    pub ready_at: Option<std::time::Instant>,
    pub exhausted: bool,
    pub reason: String,
    pub extensions: usize,
}

impl CandidateRetry {
    pub fn defer(&mut self, wait: std::time::Duration, reason: &str) {
        let now = std::time::Instant::now();
        self.ready_at = now.checked_add(wait.max(std::time::Duration::from_millis(250)));
        self.exhausted = self.ready_at.is_none();
        self.reason = reason.to_string();
    }
}

#[derive(Clone, Debug)]
pub struct DownloadRequest {
    pub id: String,
    pub protocol: DownloadProtocol,
    pub candidates: Vec<DownloadCandidate>,
    pub dest: PathBuf,
    pub method: Method,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub expected_size: Option<u64>,
    max_size: Option<u64>,
    byte_budget: Option<Arc<DownloadByteBudget>>,
    pub expected_sha1: Option<String>,
    pub expected_sha512: Option<String>,
    pub allow_resume: bool,
    pub(crate) verify_jar: bool,
    pub(crate) digest_required_for_cache: bool,
    pub(super) publisher_digest_path: Option<PathBuf>,
    pub(super) source_policy: DownloadSourcePolicy,
    pub(crate) alternate_source_available: bool,
    pub(super) retries: std::collections::HashMap<String, CandidateRetry>,
}

impl DownloadRequest {
    pub fn new(
        id: impl Into<String>,
        candidates: Vec<DownloadCandidate>,
        dest: impl Into<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            protocol: DownloadProtocol::Http,
            candidates,
            dest: dest.into(),
            method: Method::GET,
            headers: Vec::new(),
            body: None,
            expected_size: None,
            max_size: None,
            byte_budget: None,
            expected_sha1: None,
            expected_sha512: None,
            allow_resume: true,
            verify_jar: false,
            digest_required_for_cache: false,
            publisher_digest_path: None,
            source_policy: DownloadSourcePolicy::General,
            alternate_source_available: false,
            retries: Default::default(),
        }
    }

    pub(super) fn next_candidate_wait(&self) -> Option<std::time::Duration> {
        // 每次实际重试或冷却都会留下期限；已耗尽的较快来源不应提前唤醒整个任务。
        let now = std::time::Instant::now();
        self.retries.values().filter(|state| !state.exhausted)
            .filter_map(|state| state.ready_at)
            .map(|when| when.saturating_duration_since(now))
            .min()
    }

    pub fn with_protocol(mut self, protocol: DownloadProtocol) -> Self {
        self.protocol = protocol;
        self
    }

    pub fn with_method(mut self, method: Method) -> Self {
        self.method = method;
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn with_expected_size(mut self, size: u64) -> Self {
        self.expected_size = Some(size);
        self
    }

    pub fn with_max_size(mut self, size: u64) -> Self {
        self.max_size = Some(size);
        self
    }

    pub(crate) fn with_jar_validation(mut self) -> Self {
        self.verify_jar = true;
        self
    }

    pub(crate) fn with_platform_cdn_only(mut self) -> Self {
        self.source_policy = DownloadSourcePolicy::PlatformCdn;
        // 已有无摘要文件和旧分片无法证明来自受限平台，重新从允许的 CDN 获取。
        self.require_digest_for_cache().without_resume()
    }

    pub(crate) fn with_modpack_download_sources(mut self) -> Self {
        self.source_policy = DownloadSourcePolicy::Modpack;
        self
    }

    pub(crate) fn with_alternate_source(mut self, available: bool) -> Self {
        self.alternate_source_available = available;
        self
    }

    pub(crate) fn with_byte_budget(mut self, budget: Arc<DownloadByteBudget>) -> Self {
        self.byte_budget = Some(budget);
        // 未提交的请求释放额度时，其分片也必须一同清理。
        self.without_resume()
    }

    pub(crate) fn check_size_limit(&self, bytes: u64) -> Result<(), String> {
        if let Some(max_size) = self.max_size {
            if bytes > max_size {
                return Err(format!("下载文件大小超过限制: {bytes} > {max_size} 字节"));
            }
        }
        Ok(())
    }

    pub(crate) fn reserve_bytes(&self, bytes: u64) -> Result<DownloadByteReservation<'_>, String> {
        let mut reservation = DownloadByteReservation {
            request: self,
            bytes: 0,
        };
        reservation.reserve(bytes)?;
        Ok(reservation)
    }

    pub fn with_expected_sha1(mut self, sha1: impl Into<String>) -> Self {
        self.expected_sha1 = Some(sha1.into());
        self
    }

    pub fn with_expected_sha512(mut self, sha512: impl Into<String>) -> Self {
        self.expected_sha512 = Some(sha512.into());
        self
    }

    pub(crate) fn has_expected_digest(&self) -> bool {
        self.expected_sha1.is_some() || self.expected_sha512.is_some()
    }

    pub(crate) fn require_digest_for_cache(mut self) -> Self {
        self.digest_required_for_cache = true;
        self
    }

    pub(crate) fn with_maven_cache(mut self, private_cache: Option<&std::path::Path>) -> Self {
        use sha2::{Digest, Sha256};

        if let (None, None, Some(cache), [source]) = (
            &self.expected_sha1, &self.expected_sha512, private_cache, self.candidates.as_slice(),
        ) {
            if self.source_policy == DownloadSourcePolicy::General && reqwest::Url::parse(&source.url).is_ok_and(|url| {
                url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
            }) {
                // 本地记录按完整发行源 URL 区分。共享游戏目录内的文件无法自行声明可信摘要。
                let key = format!("{:x}", Sha256::digest(source.url.as_bytes()));
                self.publisher_digest_path = Some(cache.join("maven-digests-v1").join(key));
            }
        }
        self
    }

    pub fn without_resume(mut self) -> Self {
        self.allow_resume = false;
        self
    }
}
