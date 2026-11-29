//! 对响应正文逐块设置空闲超时，避免连接停滞时无限等待。
use crate::downloader::request::{DownloadRequest, DownloadSourcePolicy};
use crate::downloader::source_cooldown::is_source_pressure_error;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, IF_RANGE, RANGE, RETRY_AFTER,
};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug)]
pub(crate) struct TransferFailure {
    pub message: String,
    pub observed_url: Option<String>,
    pub status: Option<StatusCode>,
    pub retry_after: Option<Duration>,
}

impl TransferFailure {
    pub fn for_status(response: &Response) -> Self {
        let status = response.status();
        Self {
            message: format!("http status {status}"),
            observed_url: Some(response.url().to_string()),
            status: Some(status),
            retry_after: response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| parse_retry_after(value, SystemTime::now())),
        }
    }

    pub fn is_source_pressure(&self) -> bool {
        is_source_pressure_error(&self.message)
    }

    pub fn with_observed_url(mut self, observed_url: Option<String>) -> Self {
        if self.observed_url.is_none() {
            self.observed_url = observed_url;
        }
        self
    }
}

impl From<String> for TransferFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            observed_url: None,
            status: None,
            retry_after: None,
        }
    }
}

fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    let delay = if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        Duration::from_secs(value.parse::<u64>().ok()?)
    } else {
        httpdate::parse_http_date(value).ok()?.duration_since(now).ok()?
    };
    // 使用单调时钟等待，过期或溢出的期限回退到常规退避。
    (!delay.is_zero() && Instant::now().checked_add(delay).is_some()).then_some(delay)
}

pub fn build_client(connect_timeout: Duration) -> Result<Client, String> {
    build_client_with_source_policy(connect_timeout, DownloadSourcePolicy::General)
}

pub(super) fn build_client_with_source_policy(
    connect_timeout: Duration,
    source_policy: DownloadSourcePolicy,
) -> Result<Client, String> {
    let redirects = reqwest::redirect::Policy::default();
    Client::builder()
        .connect_timeout(connect_timeout)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if !source_policy.allows(attempt.url()) {
                return attempt.error("下载重定向的地址不在允许的来源内");
            }
            // HTTPS 下载不能经明文跳转改变发布方选择的内容。
            if attempt.url().scheme() != "https"
                && attempt.previous().iter().any(|url| url.scheme() == "https")
            {
                return attempt.error("HTTPS 下载不能重定向到非 HTTPS 地址");
            }
            redirects.redirect(attempt)
        }))
        .build()
        .map_err(|e| format!("build async download http client failed: {}", e))
}

pub async fn send_request(
    http: &Client,
    request: &DownloadRequest,
    url: &str,
    range: Option<(u64, u64)>,
    idle_timeout: Duration,
    cancel: &AtomicBool,
    abort: Option<&AtomicBool>,
    label: &str,
) -> Result<Response, String> {
    if stop_requested(cancel, abort) {
        return Err("cancelled".to_string());
    }
    let future = build_request(http, request, url, range, None)?.send();
    let response = wait_with_idle_timeout(future, idle_timeout, cancel, abort, label).await?;
    let response = response.map_err(|e| format!("{label} request failed: {}", e))?;
    ensure_request_endpoint(request, response.url())?;
    Ok(response)
}

pub async fn send_range_request(
    http: &Client,
    request: &DownloadRequest,
    url: &str,
    range: (u64, u64),
    if_range: Option<&str>,
    idle_timeout: Duration,
    cancel: &AtomicBool,
    abort: Option<&AtomicBool>,
    label: &str,
) -> Result<Response, String> {
    if stop_requested(cancel, abort) {
        return Err("cancelled".to_string());
    }
    let future = build_request(http, request, url, Some(range), if_range)?.send();
    let response = wait_with_idle_timeout(future, idle_timeout, cancel, abort, label).await?;
    let response = response.map_err(|e| format!("{label} request failed: {}", e))?;
    ensure_request_endpoint(request, response.url())?;
    Ok(response)
}

pub async fn read_chunk(
    response: &mut Response,
    idle_timeout: Duration,
    cancel: &AtomicBool,
    label: &str,
) -> Result<Option<Vec<u8>>, String> {
    read_chunk_with_abort(response, idle_timeout, cancel, None, label).await
}

pub async fn read_chunk_with_abort(
    response: &mut Response,
    idle_timeout: Duration,
    cancel: &AtomicBool,
    abort: Option<&AtomicBool>,
    label: &str,
) -> Result<Option<Vec<u8>>, String> {
    if stop_requested(cancel, abort) {
        return Err("cancelled".to_string());
    }
    let chunk = wait_with_idle_timeout(response.chunk(), idle_timeout, cancel, abort, label)
        .await?
        .map_err(|e| format!("{label} read failed: {}", e))?;
    Ok(chunk.map(|bytes| bytes.to_vec()))
}

fn ensure_request_endpoint(request: &DownloadRequest, url: &Url) -> Result<(), String> {
    if !request.source_policy.allows(url) {
        return Err("下载地址不在允许的来源内".to_string());
    }
    Ok(())
}

fn build_request(
    http: &Client,
    request: &DownloadRequest,
    url: &str,
    range: Option<(u64, u64)>,
    if_range: Option<&str>,
) -> Result<RequestBuilder, String> {
    let method = if range.is_some() {
        Method::GET
    } else {
        request.method.clone()
    };
    let url = Url::parse(url).map_err(|error| format!("下载地址无效: {error}"))?;
    ensure_request_endpoint(request, &url)?;
    let mut builder = http.request(method, url);
    let headers = build_headers(&request.headers)?;
    if !headers.is_empty() {
        builder = builder.headers(headers);
    }
    if let Some((start, end)) = range {
        builder = builder
            .header(RANGE, format!("bytes={start}-{end}"))
            .header(ACCEPT_ENCODING, "identity");
        if let Some(if_range) = if_range {
            let value = HeaderValue::from_str(if_range)
                .map_err(|e| format!("invalid If-Range header value: {e}"))?;
            builder = builder.header(IF_RANGE, value);
        }
    } else if request.method == Method::GET {
        builder = builder.header(ACCEPT_ENCODING, "identity");
    } else if let Some(body) = &request.body {
        builder = builder.body(body.clone());
    }
    Ok(builder)
}

fn build_headers(headers: &[(String, String)]) -> Result<HeaderMap, String> {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| format!("invalid header name {name}: {e}"))?;
        let value =
            HeaderValue::from_str(value).map_err(|e| format!("invalid header value: {e}"))?;
        out.insert(name, value);
    }
    Ok(out)
}

async fn wait_with_idle_timeout<F, T>(
    future: F,
    idle_timeout: Duration,
    cancel: &AtomicBool,
    abort: Option<&AtomicBool>,
    label: &str,
) -> Result<T, String>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(future);
    let started = Instant::now();
    loop {
        if stop_requested(cancel, abort) {
            return Err("cancelled".to_string());
        }

        let tick = if idle_timeout.is_zero() {
            Duration::from_millis(250)
        } else {
            let remaining = idle_timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(format!(
                    "{label} timed out after {}s idle",
                    idle_timeout.as_secs()
                ));
            }
            remaining.min(Duration::from_millis(250))
        };

        tokio::select! {
            result = &mut future => return Ok(result),
            _ = tokio::time::sleep(tick) => {}
        }
    }
}

fn stop_requested(cancel: &AtomicBool, abort: Option<&AtomicBool>) -> bool {
    cancel.load(Ordering::Relaxed)
        || abort
            .map(|abort| abort.load(Ordering::Relaxed))
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 无摘要请求仅允许平台加密地址且不会续用旧分片() {
        let request = DownloadRequest::new("test", Vec::new(), "unused").with_platform_cdn_only();
        for url in ["https://cdn.modrinth.com/a.jar", "https://edge.forgecdn.net/a.jar"] {
            assert!(ensure_request_endpoint(&request, &Url::parse(url).unwrap()).is_ok());
        }
        for url in [
            "http://cdn.modrinth.com/a.jar",
            "https://cdn.modrinth.com:444/a.jar",
            "https://name@edge.forgecdn.net/a.jar",
            "https://edge.forgecdn.net.invalid/a.jar",
            "https://mirror.example.invalid/a.jar",
        ] {
            assert!(ensure_request_endpoint(&request, &Url::parse(url).unwrap()).is_err());
        }
        assert!(!request.allow_resume);
        assert!(request.digest_required_for_cache);
    }

    #[test]
    fn 整合包请求和重定向共用平台与固定镜像来源规则() {
        let request = DownloadRequest::new("test", Vec::new(), "unused")
            .with_expected_sha1("a".repeat(40))
            .with_modpack_download_sources();
        for (url, allowed) in [
            ("https://cdn.modrinth.com/mod.jar", true),
            ("https://edge.forgecdn.net/mod.jar", true),
            ("https://mod.mcimirror.top/mod.jar", true),
            ("https://github.com/project/releases/download/v1/mod.jar", true),
            ("https://release-assets.githubusercontent.com/mod.jar", true),
            ("https://gitlab.com/project/mod.jar", true),
            ("http://mod.mcimirror.top/mod.jar", false),
            ("https://unverified.invalid/mod.jar", false),
        ] {
            let url = Url::parse(url).unwrap();
            assert_eq!(ensure_request_endpoint(&request, &url).is_ok(), allowed);
            assert_eq!(request.source_policy.allows(&url), allowed);
        }
    }

    #[test]
    fn 服务端重试时间支持秒数和绝对日期() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let future = httpdate::fmt_http_date(now + Duration::from_secs(90));
        assert_eq!(
            parse_retry_after(&future, now),
            Some(Duration::from_secs(90))
        );
        assert_eq!(
            parse_retry_after(" 42 ", now),
            Some(Duration::from_secs(42))
        );
        assert_eq!(parse_retry_after(&httpdate::fmt_http_date(now), now), None);
        assert_eq!(parse_retry_after("18446744073709551616", now), None);
    }
}
