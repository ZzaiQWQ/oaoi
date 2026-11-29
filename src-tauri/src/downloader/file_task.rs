
use crate::downloader::async_http::{self, TransferFailure};
use crate::downloader::event::{
    DownloadEvent, DownloadOutcome, DownloadProgress, DownloadResult, EventHandler, SegmentProgress,
};
use crate::downloader::fs as download_fs;
use crate::downloader::health::{CandidateHealth, CandidateHealthAction, CandidateHealthConfig};
use crate::downloader::options::DownloadEngineOptions;
use crate::downloader::pool::{ConnectionPermit, ConnectionPool};
use crate::downloader::probe::{
    is_strong_etag, parse_content_range, probe_candidate, resolve_total, RangeProbe,
};
use crate::downloader::request::{DownloadProtocol, DownloadRequest};
use crate::downloader::resume::{candidate_resume_state, save_resume_state, CandidateResume, ResumeIdentity};
#[cfg(test)]
use crate::downloader::resume::load_resume_state;
use crate::downloader::segment::{
    active_segments, all_segments_done, current_downloaded, first_segment_error, fresh_segments,
    max_connections_for_size, next_waiting_segment, snapshot_segments, split_largest_segment,
    update_max_connections_seen, FileRuntimeState, Segment,
};
use crate::downloader::source_cooldown::SourceCooldowns;
use crate::downloader::source_selector;
use crate::downloader::throttle::GlobalThrottle;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_RANGE, ETAG, LAST_MODIFIED};
use reqwest::{Method, StatusCode};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct CandidateAttemptError {
    failure: TransferFailure,
    kind: CandidateAttemptErrorKind,
}

enum RangedDownloadError {
    BadResume(String),
    Other(TransferFailure),
}

impl From<String> for RangedDownloadError {
    fn from(message: String) -> Self {
        Self::Other(message.into())
    }
}

impl From<TransferFailure> for RangedDownloadError {
    fn from(failure: TransferFailure) -> Self {
        Self::Other(failure)
    }
}

struct TransientPartCleanup {
    path: PathBuf,
    armed: bool,
}

impl TransientPartCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TransientPartCleanup {
    fn drop(&mut self) {
        if self.armed {
            // 只清理本轮的临时文件，保留尚未替换的旧断点。
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CandidateAttemptErrorKind {
    Ordinary,
    ResumeUnavailable,
    LocalTerminal,
}

#[derive(Clone, Debug)]
enum RangeIdentityValidator {
    StrongEtag(String),
    LastModified(String),
}

impl RangeIdentityValidator {
    fn value(&self) -> &str {
        match self {
            Self::StrongEtag(value) | Self::LastModified(value) => value,
        }
    }

    fn validate_response(&self, headers: &HeaderMap) -> Result<(), String> {
        let (name, expected) = match self {
            Self::StrongEtag(expected) => (ETAG, expected),
            Self::LastModified(expected) => (LAST_MODIFIED, expected),
        };
        let Some(actual) = headers.get(name) else {
            return Ok(());
        };
        let actual = actual
            .to_str()
            .map_err(|e| format!("invalid range identity header: {e}"))?;
        if actual != expected {
            return Err(format!(
                "range identity changed: expected {expected}, got {actual}"
            ));
        }
        Ok(())
    }
}

impl CandidateAttemptError {
    fn resume_unavailable(message: &str) -> Self {
        Self {
            failure: message.to_string().into(),
            kind: CandidateAttemptErrorKind::ResumeUnavailable,
        }
    }
}

impl From<TransferFailure> for CandidateAttemptError {
    fn from(failure: TransferFailure) -> Self {
        let kind = if is_local_terminal_error(&failure.message) {
            CandidateAttemptErrorKind::LocalTerminal
        } else {
            CandidateAttemptErrorKind::Ordinary
        };
        Self { failure, kind }
    }
}

impl From<String> for CandidateAttemptError {
    fn from(message: String) -> Self {
        Self::from(TransferFailure::from(message))
    }
}

#[derive(Debug)]
pub enum FileTaskAttempt {
    Finished(DownloadResult),
    Failed {
        request_id: String,
        dest: PathBuf,
        error: String,
    },
    Deferred {
        request: DownloadRequest,
        wait: Duration,
        reason: String,
    },
}

#[derive(Debug)]
enum FileTaskResult {
    Finished(DownloadResult),
    Deferred { wait: Duration, reason: String },
}

pub struct FileTask {
    http: reqwest::Client,
    runtime: Arc<tokio::runtime::Runtime>,
    options: DownloadEngineOptions,
    pool: Arc<ConnectionPool>,
    throttle: Arc<GlobalThrottle>,
    cooldowns: Arc<SourceCooldowns>,
    cancel: Arc<AtomicBool>,
    on_event: EventHandler,
    file_index: usize,
    file_total: usize,
    retry_attempt_offset: usize,
}

impl FileTask {
    pub fn new(
        http: reqwest::Client,
        runtime: Arc<tokio::runtime::Runtime>,
        options: DownloadEngineOptions,
        pool: Arc<ConnectionPool>,
        throttle: Arc<GlobalThrottle>,
        cooldowns: Arc<SourceCooldowns>,
        cancel: Arc<AtomicBool>,
        on_event: EventHandler,
        file_index: usize,
        file_total: usize,
    ) -> Self {
        Self {
            http,
            runtime,
            options,
            pool,
            throttle,
            cooldowns,
            cancel,
            on_event,
            file_index,
            file_total,
            retry_attempt_offset: 0,
        }
    }

    pub fn run(&mut self, request: DownloadRequest) -> DownloadOutcome {
        match self.run_attempt(request, true) {
            FileTaskAttempt::Finished(result) => DownloadOutcome::Finished(result),
            FileTaskAttempt::Failed {
                request_id,
                dest,
                error,
            } => DownloadOutcome::Failed {
                request_id,
                dest,
                error,
            },
            FileTaskAttempt::Deferred {
                request, reason, ..
            } => {
                let error = format!("download deferred without scheduler: {reason}");
                (self.on_event)(DownloadEvent::FileFailed {
                    request_id: request.id.clone(),
                    dest: request.dest.clone(),
                    error: error.clone(),
                });
                DownloadOutcome::Failed {
                    request_id: request.id,
                    dest: request.dest,
                    error,
                }
            }
        }
    }

    pub fn run_attempt(&mut self, mut request: DownloadRequest, emit_started: bool) -> FileTaskAttempt {
        if emit_started {
            (self.on_event)(DownloadEvent::FileStarted {
                request_id: request.id.clone(),
                file_index: self.file_index,
                file_total: self.file_total,
                dest: request.dest.clone(),
            });
        }

        match self.try_run(&mut request) {
            Ok(FileTaskResult::Finished(result)) => {
                (self.on_event)(DownloadEvent::FileFinished(result.clone()));
                FileTaskAttempt::Finished(result)
            }
            Ok(FileTaskResult::Deferred { wait, reason }) => FileTaskAttempt::Deferred {
                request,
                wait,
                reason,
            },
            Err(error) => {
                (self.on_event)(DownloadEvent::FileFailed {
                    request_id: request.id.clone(),
                    dest: request.dest.clone(),
                    error: error.clone(),
                });
                FileTaskAttempt::Failed {
                    request_id: request.id,
                    dest: request.dest,
                    error,
                }
            }
        }
    }

    fn try_run(&mut self, request: &mut DownloadRequest) -> Result<FileTaskResult, String> {
        validate_request(request)?;
        if self.cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        let can_verify_digest = request.has_expected_digest() || request.publisher_digest_path.is_some();
        #[cfg(windows)]
        if can_verify_digest && cache_has_no_sidecars(&request.dest) {
            // 摘要命中只读验证，存在备份、断点或重下需求时使用完整的目标写锁。
            if let Some(bytes) = self.verified_cached_size(request, &request.dest)? {
                return self.finish_cached(request, bytes, false);
            }
        }
        let _destination = match super::manager::lock_destinations([request.dest.as_path()], || {
            if self.cancel.load(Ordering::Relaxed) { Err("download cancelled".into()) } else { Ok(()) }
        }) {
            Ok(guard) => guard,
            Err(error) => {
                #[cfg(windows)]
                if let Some(bytes) = self.readonly_cached_size(request)? {
                    return self.finish_cached(request, bytes, false);
                }
                return Err(error);
            }
        };
        let replacement_pending = download_fs::check_replacement_state(&request.dest)?;
        if replacement_pending && can_verify_digest && !request.dest.exists() {
            let backup = download_fs::replacement_backup_path(&request.dest);
            if self.verified_cached_size(request, &backup)?.is_some() {
                download_fs::recover_interrupted_replace(&request.dest)?;
            }
        }
        // 流式兜底文件不可续传，新任务开始时直接清理上次异常退出的残留。
        let _ = fs::remove_file(download_fs::streaming_fallback_path(&request.dest));

        if can_verify_digest || !(replacement_pending || request.digest_required_for_cache) {
            if let Some(bytes) = self.verified_cached_size(request, &request.dest)? {
                return self.finish_cached(request, bytes, can_verify_digest);
            }
        }

        let candidates = source_selector::plan_candidates(
            request,
            dedupe_candidates(&request.candidates),
            &self.cooldowns,
            &self.options,
        );
        if candidates.is_empty() {
            return Err("no usable download candidates".to_string());
        }
        let mut failures = Vec::new();
        let mut defer_wait = None;
        let mut defer_reasons = Vec::new();
        let mut streaming_fallbacks = Vec::new();

        for (candidate_index, candidate) in candidates.iter().enumerate() {
            let has_next_candidate =
                request.alternate_source_available || candidate_index + 1 < candidates.len();
            let progress = request.retries.entry(candidate.url.clone()).or_default();
            if progress.exhausted {
                failures.push(format!("{}: {}", candidate.url, progress.reason));
                continue;
            }
            if let Some(wait) = progress.ready_at.and_then(|when| when.checked_duration_since(Instant::now())) {
                remember_defer(&mut defer_wait, &mut defer_reasons, wait, progress.reason.clone());
                continue;
            }
            let attempt = progress.attempts;

            'candidate_attempt: {
                if self.cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".to_string());
                }

                if let Some(cooldown) = self.cooldowns.remaining_for_url(&candidate.url) {
                    let reason = format!(
                        "source cooling down: {} for {}s ({})",
                        cooldown.key,
                        cooldown.remaining.as_secs(),
                        cooldown.reason
                    );
                    // 其他文件可能继续延长同源冷却。只有等到该源自己的期限才计算延期。
                    if progress.ready_at.is_some() {
                        progress.extensions += 1;
                    }
                    if progress.extensions > self.options.candidate_retry_attempts.max(1) {
                        progress.exhausted = true;
                        progress.reason = reason.clone();
                        failures.push(format!("{}: {reason}", candidate.url));
                        break 'candidate_attempt;
                    }
                    progress.defer(cooldown.remaining, &reason);
                    self.emit_candidate_skipped(
                        request,
                        candidate_index,
                        candidates.len(),
                        &candidate.url,
                        &reason,
                    );
                    remember_defer(
                        &mut defer_wait,
                        &mut defer_reasons,
                        cooldown.remaining,
                        reason.clone(),
                    );
                    failures.push(format!("{}: {}", candidate.url, reason));
                    break 'candidate_attempt;
                }

                progress.attempts += 1;
                progress.ready_at = None;
                progress.extensions = 0;
                self.retry_attempt_offset = attempt;
                (self.on_event)(DownloadEvent::CandidateStarted {
                    request_id: request.id.clone(),
                    candidate_index,
                    candidate_total: candidates.len(),
                    url: candidate.url.clone(),
                });

                match self.try_candidate(
                    request,
                    &candidate.url,
                    candidate_index,
                    candidates.len(),
                    has_next_candidate,
                ) {
                    Ok(result) => return Ok(FileTaskResult::Finished(result)),
                    Err(error) => {
                        let CandidateAttemptError {
                            failure,
                            kind: error_kind,
                        } = error;
                        let error_message = &failure.message;
                        if error_kind == CandidateAttemptErrorKind::LocalTerminal {
                            self.emit_candidate_failed(
                                request,
                                candidate_index,
                                candidates.len(),
                                &candidate.url,
                                error_message,
                            );
                            return Err(failure.message);
                        }
                        let pressure_wait =
                            self.record_source_pressure(request, &candidate.url, &failure);

                        let retryable = attempt < self.options.candidate_retry_attempts
                            && (pressure_wait.is_some() || self.should_retry_candidate(error_message, attempt));
                        let progress = request.retries.get_mut(&candidate.url).unwrap();
                        progress.exhausted = !retryable;
                        progress.reason = error_message.clone();
                        if retryable {
                            progress.defer(pressure_wait.unwrap_or(self.options.candidate_retry_delay), error_message);
                            self.emit_candidate_retrying(
                                request,
                                candidate_index,
                                candidates.len(),
                                &candidate.url,
                                attempt + 1,
                                error_message,
                            );
                            remember_defer(
                                &mut defer_wait,
                                &mut defer_reasons,
                                pressure_wait.unwrap_or(self.options.candidate_retry_delay),
                                error_message.clone(),
                            );
                        }

                        self.emit_candidate_failed(
                            request,
                            candidate_index,
                            candidates.len(),
                            &candidate.url,
                            error_message,
                        );
                        if let Some(wait) = pressure_wait {
                            remember_defer(
                                &mut defer_wait,
                                &mut defer_reasons,
                                wait,
                                error_message.clone(),
                            );
                        }
                        if error_kind == CandidateAttemptErrorKind::ResumeUnavailable {
                            if !streaming_fallbacks
                                .iter()
                                .any(|(index, _)| *index == candidate_index)
                            {
                                streaming_fallbacks.push((candidate_index, error_message.clone()));
                            }
                        }
                        failures.push(format!("{}: {}", candidate.url, error_message));
                        break 'candidate_attempt;
                    }
                }
            }
        }

        if !streaming_fallbacks.is_empty() {
            // 有可续传数据时使用独立临时文件；禁用续传时直接从零流式重试。
            match self.try_streaming_fallbacks(request, &candidates, &streaming_fallbacks) {
                Ok(FileTaskResult::Finished(result)) => {
                    return Ok(FileTaskResult::Finished(result));
                }
                Ok(FileTaskResult::Deferred { wait, reason }) => {
                    remember_defer(&mut defer_wait, &mut defer_reasons, wait, reason);
                }
                Err(error) if is_local_terminal_error(&error) => return Err(error),
                Err(error) => failures.push(error),
            }
        }

        if let Some(wait) = defer_wait {
            return Ok(FileTaskResult::Deferred {
                wait: request.next_candidate_wait().unwrap_or(wait),
                reason: summarize_defer_reasons(&defer_reasons, &failures),
            });
        }

        Err(format!("all candidates failed: {}", failures.join(" | ")))
    }

    #[cfg(windows)]
    fn readonly_cached_size(&self, request: &DownloadRequest) -> Result<Option<u64>, String> {
        let can_verify_digest = request.has_expected_digest() || request.publisher_digest_path.is_some();
        if self.cancel.load(Ordering::Relaxed)
            || (!can_verify_digest && (!request.verify_jar || request.digest_required_for_cache))
        {
            return Ok(None);
        }
        for path in download_fs::managed_paths(&request.dest) {
            if path.file_name().is_some_and(|name| super::manager::is_lock_name(name)) {
                return Ok(None);
            }
            download_fs::ensure_managed_path_safe(&path)?;
        }
        if download_fs::check_replacement_state(&request.dest)? && !can_verify_digest {
            return Ok(None);
        }
        self.verified_cached_size(request, &request.dest)
    }

    fn finish_cached(&self, request: &DownloadRequest, bytes: u64, confirm: bool) -> Result<FileTaskResult, String> {
        request.reserve_bytes(bytes)?.commit();
        if confirm {
            download_fs::confirm_verified_replacement(&request.dest);
        }
        Ok(FileTaskResult::Finished(DownloadResult {
            request_id: request.id.clone(), dest: request.dest.clone(), url: String::new(),
            bytes, sha1: request.expected_sha1.clone(), ranged: false, max_file_connections_seen: 0,
        }))
    }

    fn verified_cached_size(
        &self,
        request: &DownloadRequest,
        path: &Path,
    ) -> Result<Option<u64>, String> {
        let Ok(mut file) = download_fs::open_stable_read(path) else {
            return Ok(None);
        };
        let bytes = file.metadata().map_err(|error| error.to_string())?.len();
        if request.check_size_limit(bytes).is_err() {
            return Ok(None);
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        if request.expected_size.is_some_and(|expected| expected != bytes) {
            return Ok(None);
        }
        let verified = if request.has_expected_digest() {
            // 摘要和归档结构都读这个句柄，目录项在验证期间不能被替换。
            match download_fs::digest_mismatch_reader(
                &mut file,
                request.expected_sha1.as_deref(),
                request.expected_sha512.as_deref(),
                Some(&self.cancel),
            ) {
                Ok(mismatch) => mismatch.is_none(),
                Err(error) if error == "cancelled" => return Err(error),
                Err(_) => false,
            }
        } else if request.digest_required_for_cache {
            let Some(digest) = request.publisher_digest_path.as_deref().and_then(read_publisher_digest) else {
                return Ok(None);
            };
            match download_fs::hash_reader_sha256(&mut file, Some(&self.cancel)) {
                Ok(actual) => digest == actual,
                Err(error) if error == "cancelled" => return Err(error),
                Err(_) => false,
            }
        } else {
            request.verify_jar || request.expected_size.is_some()
        };
        if verified
            && request.verify_jar
            && download_fs::verify_jar_reader_integrity(&mut file, path, Some(&self.cancel)).is_err()
        {
            return if self.cancel.load(Ordering::Relaxed) {
                Err("cancelled".to_string())
            } else {
                Ok(None)
            };
        }
        Ok(verified.then_some(bytes))
    }

    fn finalize_request_part(
        &self,
        request: &DownloadRequest,
        part: &Path,
        expected_size: Option<u64>,
        publisher_digest: Option<String>,
    ) -> Result<(), String> {
        if let Some(expected) = publisher_digest.as_deref() {
            // 以网络字节计算记录，再校验磁盘副本。不能从共享目录里的旧分片生成来源记录。
            let mut file = download_fs::open_stable_read(part)?;
            if download_fs::hash_reader_sha256(&mut file, Some(&self.cancel))? != expected {
                return Err("sha256 check failed: downloaded data differs from publisher bytes".into());
            }
        }
        if request.verify_jar {
            download_fs::verify_jar_integrity(part, Some(&self.cancel))?;
        }
        download_fs::finalize_part_file_with_cancel(
            part,
            &request.dest,
            expected_size,
            request.expected_sha1.as_deref(),
            request.expected_sha512.as_deref(),
            &self.cancel,
        )?;
        if let (Some(path), Some(digest)) = (&request.publisher_digest_path, &publisher_digest) {
            // 本地记录不可写时下载仍然有效，只会错过后续的离线复用。
            let _ = write_publisher_digest(path, digest);
        }
        Ok(())
    }

    fn record_source_pressure(
        &self,
        request: &DownloadRequest,
        candidate_url: &str,
        failure: &TransferFailure,
    ) -> Option<Duration> {
        if !failure.is_source_pressure() {
            return None;
        }
        let reason = &failure.message;
        let duration = failure
            .retry_after
            .unwrap_or(self.options.source_cooldown_duration);
        let (url, cooldown) = if let Some(observed_url) = failure.observed_url.as_deref() {
            let cooldown = self.cooldowns.mark_url(observed_url, reason, duration);
            self.cooldowns.mark_alias(candidate_url, observed_url);
            (observed_url, cooldown)
        } else {
            // 响应头未到达时无法确认失败在哪一跳，只延后这一请求。
            (
                candidate_url,
                self.cooldowns.mark_request(candidate_url, reason, duration),
            )
        };
        self.emit_source_cooling_down(
            request,
            url,
            &cooldown.key,
            cooldown.remaining,
            &cooldown.reason,
        );
        Some(cooldown.remaining)
    }

    fn try_streaming_fallbacks(
        &mut self,
        request: &mut DownloadRequest,
        candidates: &[crate::downloader::request::DownloadCandidate],
        fallbacks: &[(usize, String)],
    ) -> Result<FileTaskResult, String> {
        let mut failures = Vec::new();
        let mut defer_wait = None;
        let mut defer_reasons = Vec::new();
        let preserve_resume_artifacts = request.allow_resume && has_resume_artifacts(&request.dest);
        for (fallback_index, (candidate_index, range_error)) in fallbacks.iter().enumerate() {
            if self.cancel.load(Ordering::Relaxed) {
                return Err("cancelled".to_string());
            }
            // 全量 GET 从原入口重新选择跳转，探测地址可能仅适用于 Range 请求。
            let url = &candidates[*candidate_index].url;
            self.retry_attempt_offset = request.retries[url].attempts.saturating_sub(1);

            if let Some(cooldown) = self.cooldowns.remaining_for_url(url) {
                let reason = format!(
                    "source cooling down: {} for {}s ({})",
                    cooldown.key,
                    cooldown.remaining.as_secs(),
                    cooldown.reason
                );
                let progress = request.retries.get_mut(url).unwrap();
                if progress.attempts <= self.options.candidate_retry_attempts {
                    progress.defer(cooldown.remaining, &reason);
                }
                self.emit_candidate_skipped(
                    request,
                    *candidate_index,
                    candidates.len(),
                    url,
                    &reason,
                );
                remember_defer(
                    &mut defer_wait,
                    &mut defer_reasons,
                    cooldown.remaining,
                    reason.clone(),
                );
                failures.push(format!("{}: {}", url, reason));
                continue;
            }

            (self.on_event)(DownloadEvent::CandidateStarted {
                request_id: request.id.clone(),
                candidate_index: *candidate_index,
                candidate_total: candidates.len(),
                url: url.clone(),
            });
            let has_next_candidate =
                request.alternate_source_available || fallback_index + 1 < fallbacks.len();
            match self.download_streaming(
                request,
                url,
                request.expected_size,
                false,
                *candidate_index,
                candidates.len(),
                has_next_candidate,
                preserve_resume_artifacts,
            ) {
                Ok(result) => return Ok(FileTaskResult::Finished(result)),
                Err(stream_error) if stream_error.failure.message == "cancelled" => {
                    return Err(stream_error.failure.message);
                }
                Err(stream_error) => {
                    let error = format!(
                        "ranged download failed: {}; streaming fallback failed: {}",
                        range_error, stream_error.failure.message
                    );
                    self.emit_candidate_failed(
                        request,
                        *candidate_index,
                        candidates.len(),
                        url,
                        &error,
                    );
                    if stream_error.kind == CandidateAttemptErrorKind::LocalTerminal {
                        return Err(error);
                    }
                    let pressure = self.record_source_pressure(request, url, &stream_error.failure);
                    let retryable = self.retry_attempt_offset < self.options.candidate_retry_attempts
                        && (pressure.is_some() || self.should_retry_candidate(&stream_error.failure.message, self.retry_attempt_offset));
                    let progress = request.retries.get_mut(url).unwrap();
                    progress.exhausted = !retryable;
                    progress.reason = error.clone();
                    if retryable {
                        let wait = pressure.unwrap_or(self.options.candidate_retry_delay);
                        progress.defer(wait, &error);
                        remember_defer(&mut defer_wait, &mut defer_reasons, wait, error.clone());
                    } else if let Some(wait) = pressure {
                        remember_defer(&mut defer_wait, &mut defer_reasons, wait, error.clone());
                    }
                    failures.push(format!("{}: {}", url, error));
                }
            }
        }

        if let Some(wait) = defer_wait {
            return Ok(FileTaskResult::Deferred {
                wait,
                reason: summarize_defer_reasons(&defer_reasons, &failures),
            });
        }

        Err(format!(
            "all streaming fallbacks failed: {}",
            failures.join(" | ")
        ))
    }

    fn try_candidate(
        &self,
        request: &DownloadRequest,
        url: &str,
        candidate_index: usize,
        candidate_total: usize,
        has_next_candidate: bool,
    ) -> Result<DownloadResult, CandidateAttemptError> {
        let wants_resume = request.allow_resume && has_resume_artifacts(&request.dest);
        if request.method != Method::GET {
            if wants_resume {
                return Err(CandidateAttemptError::resume_unavailable(
                    "resume unavailable on this candidate: method does not support range",
                ));
            }
            return self.download_streaming(
                request,
                url,
                request.expected_size,
                false,
                candidate_index,
                candidate_total,
                has_next_candidate,
                false,
            );
        }

        let probe_result = {
            let _permit = self.pool.acquire(&self.cancel)?;
            self.runtime.block_on(probe_candidate(
                &self.http,
                request,
                url,
                &self.cancel,
                self.options.source_probe_timeout,
                self.options.source_probe_bytes,
            ))
        };
        let probe = match probe_result {
            Ok(probe) => probe,
            Err(mut probe_error) => {
                if probe_error.message == "cancelled"
                    || probe_error.status == Some(StatusCode::TOO_MANY_REQUESTS)
                    || (probe_error.retry_after.is_some() && probe_error.is_source_pressure())
                {
                    return Err(probe_error.into());
                }
                if wants_resume {
                    // 有些来源只拒绝带 Range 的 GET。保留断点，用独立的全量暂存文件验证。
                    let unavailable = probe_error.status == Some(StatusCode::FORBIDDEN)
                        || is_resume_probe_unavailable(&probe_error.message);
                    probe_error.message = format!(
                        "resume unavailable on this candidate: range probe failed: {}",
                        probe_error.message
                    );
                    let mut error = CandidateAttemptError::from(probe_error);
                    if unavailable {
                        error.kind = CandidateAttemptErrorKind::ResumeUnavailable;
                    }
                    return Err(error);
                }
                return self
                    .download_streaming(
                        request,
                        url,
                        request.expected_size,
                        false,
                        candidate_index,
                        candidate_total,
                        has_next_candidate,
                        false,
                    )
                    .map_err(|mut stream_error| {
                        if stream_error.failure.message == "cancelled" {
                            return stream_error;
                        }
                        let detail = format!(
                            "range probe failed: {}; streaming fallback failed: {}",
                            probe_error.message, stream_error.failure.message
                        );
                        if !stream_error.failure.is_source_pressure()
                            && probe_error.is_source_pressure()
                        {
                            stream_error.failure = probe_error;
                        }
                        stream_error.failure.message = detail;
                        stream_error
                    });
            }
        };

        // Range 探测的长度只适用于探测到的表示。
        let ranged_total = if probe.accepts_range
            && (request.has_expected_digest() || range_identity_validator(&probe).is_some())
        {
            resolve_total(probe.total, request.expected_size)
                .map_err(|error| CandidateAttemptError::resume_unavailable(&error))?
        } else {
            None
        };
        if let Some(total) = ranged_total {
            let ranged_result = self.download_ranged_with_resume_recovery(
                request,
                &probe,
                total,
                candidate_index,
                candidate_total,
                has_next_candidate,
            );
            ranged_result.map_err(|failure| {
                let mut error = CandidateAttemptError::from(failure);
                if error.kind == CandidateAttemptErrorKind::Ordinary
                    && is_ranged_resume_unavailable(&error.failure.message)
                    && !(request.alternate_source_available
                        && error.failure.message.starts_with("switch candidate:"))
                {
                    // 换归档来源的决定由外层执行，其余远端 Range 错误可以回退到流式。
                    error.kind = CandidateAttemptErrorKind::ResumeUnavailable;
                }
                error
            })
        } else if wants_resume {
            Err(CandidateAttemptError::resume_unavailable(
                "resume unavailable on this candidate: no verifiable range representation",
            ))
        } else {
            self.download_streaming(
                request,
                url,
                request.expected_size,
                false,
                candidate_index,
                candidate_total,
                has_next_candidate,
                false,
            )
        }
    }

    fn download_ranged_with_resume_recovery(
        &self,
        request: &DownloadRequest,
        probe: &RangeProbe,
        total: u64,
        candidate_index: usize,
        candidate_total: usize,
        has_next_candidate: bool,
    ) -> Result<DownloadResult, TransferFailure> {
        match self.download_ranged(
            request,
            probe,
            total,
            candidate_index,
            candidate_total,
            has_next_candidate,
            true,
        ) {
            Ok(result) => Ok(result),
            Err(RangedDownloadError::Other(error)) => Err(error),
            Err(RangedDownloadError::BadResume(error)) => {
                // 复用的旧字节可能已经损坏，不能凭一次混合校验判定当前源不可用。
                self.emit_candidate_retrying(
                    request,
                    candidate_index,
                    candidate_total,
                    &probe.url,
                    0,
                    &format!("断点校验失败，从零重试: {error}"),
                );
                if self.cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".to_string().into());
                }
                self.download_ranged(
                    request,
                    probe,
                    total,
                    candidate_index,
                    candidate_total,
                    has_next_candidate,
                    false,
                )
                .map_err(|error| match error {
                    RangedDownloadError::BadResume(message) => message.into(),
                    RangedDownloadError::Other(failure) => failure,
                })
            }
        }
    }

    fn download_ranged(
        &self,
        request: &DownloadRequest,
        probe: &RangeProbe,
        total: u64,
        candidate_index: usize,
        candidate_total: usize,
        has_next_candidate: bool,
        resume_existing: bool,
    ) -> Result<DownloadResult, RangedDownloadError> {
        // Range 下载会预分配整份文件，先检查单文件和整批额度。
        let reservation = request.reserve_bytes(total)?;
        download_fs::prepare_parent(&request.dest)?;
        let old_part = download_fs::partial_path(&request.dest);
        let resume = download_fs::resume_path(&request.dest);
        download_fs::ensure_managed_path_safe(&old_part)?;
        download_fs::ensure_managed_path_safe(&resume)?;
        let range_validator = range_identity_validator(probe);
        let identity = ResumeIdentity {
            source_url: probe.source_url.clone(),
            final_url: probe.url.clone(),
            total,
            expected_sha1: request.expected_sha1.clone(),
            expected_sha512: request.expected_sha512.clone(),
            etag: probe.etag.clone(),
            last_modified: match &range_validator {
                Some(RangeIdentityValidator::LastModified(value)) => Some(value.clone()),
                _ => None,
            },
        };
        let mut resume_state = if request.allow_resume && resume_existing {
            candidate_resume_state(&resume, &old_part, &identity)
        } else {
            CandidateResume::Unusable
        };
        if matches!(resume_state, CandidateResume::Unusable) {
            // 只有确认旧游标已经退役，才允许重新使用存放旧分片的文件。
            if remove_resume_file(&resume).is_err() {
                resume_state = CandidateResume::TemporarilyUnavailable;
            } else if !request.allow_resume || !resume_existing {
                self.discard_resume_artifacts(&request.dest);
            }
        }
        let preserve_old = matches!(
            resume_state,
            CandidateResume::DifferentRepresentation | CandidateResume::TemporarilyUnavailable
        );
        let part = if preserve_old {
            // 新 CDN 先写独立的临时文件，校验和发布成功后再清理原有断点。
            download_fs::streaming_fallback_path(&request.dest)
        } else {
            old_part
        };
        if preserve_old {
            download_fs::ensure_managed_path_safe(&part)?;
            remove_resume_file(&part)?;
        }
        let _transient_part = preserve_old.then(|| TransientPartCleanup::new(part.clone()));
        let segments = match resume_state {
            CandidateResume::Matches(segments) => segments,
            _ => fresh_segments(total),
        };
        if let Err(error) = download_fs::ensure_part_file(&part, total) {
            if !request.allow_resume && !preserve_old {
                self.discard_resume_artifacts(&request.dest);
            }
            return Err(error.into());
        }

        let abort = Arc::new(AtomicBool::new(false));
        let durability_lock = Arc::new(Mutex::new(()));
        let mut handles = Vec::new();
        let mut target_connections = 1_usize;
        let max_for_file = max_connections_for_size(
            total,
            self.options.min_split_size,
            self.options
                .max_connections_per_file
                .min(self.pool.limit())
                .max(1),
        );
        let collect_digest = request.publisher_digest_path.is_some()
            && probe.url.starts_with("https://")
            && max_for_file == 1
            && segments.len() == 1;
        let publisher_digest = if collect_digest {
            let cursor = segments[0].downloaded();
            if cursor == 0 {
                Some(Sha256::new())
            } else {
                // 旧字节必须匹配客户端此前记录的 HTTPS 前缀摘要，才可继续累计发行源摘要。
                Some(restore_publisher_prefix(request, &part, &identity, cursor, &self.cancel)?)
            }
        } else {
            if request.digest_required_for_cache
                && !request.has_expected_digest()
                && segments.iter().any(|segment| segment.downloaded() > 0)
            {
                return Err(RangedDownloadError::BadResume("缺少可核验的续传前缀".to_string()));
            }
            None
        };
        let mut state = FileRuntimeState::new(request.id.clone(), total, segments);
        state.publisher_digest = publisher_digest.map(Mutex::new);
        let state = Arc::new(state);
        let mut last_expand = Instant::now();
        let mut last_progress = Instant::now();
        let mut last_resume_flush = Instant::now();
        let mut last_bytes = current_downloaded(&state);
        let used_saved_bytes = last_bytes > 0;
        let mut health = CandidateHealth::new(Instant::now());
        let health_config = self.candidate_health_config();

        loop {
            if self.cancel.load(Ordering::Relaxed) {
                abort.store(true, Ordering::Relaxed);
                join_handles(handles);
                self.finish_ranged_interruption(
                    preserve_old,
                    request,
                    &part,
                    &resume,
                    &state,
                    &identity,
                    &durability_lock,
                );
                return Err("cancelled".to_string().into());
            }

            if let Some(error) = first_segment_error(&state) {
                abort.store(true, Ordering::Relaxed);
                join_handles(handles);
                self.finish_ranged_interruption(
                    preserve_old,
                    request,
                    &part,
                    &resume,
                    &state,
                    &identity,
                    &durability_lock,
                );
                return Err(error.into());
            }

            if all_segments_done(&state) {
                break;
            }

            if last_expand.elapsed() >= self.options.slow_start_interval
                && active_segments(&state) >= target_connections
                && target_connections < max_for_file
            {
                target_connections = (target_connections * 2).min(max_for_file);
                last_expand = Instant::now();
            }

            self.spawn_waiting_segments(
                &mut handles,
                request,
                &probe.url,
                &part,
                &state,
                &abort,
                &durability_lock,
                range_validator.as_ref(),
                target_connections,
            );

            while !abort.load(Ordering::Relaxed) && active_segments(&state) < target_connections {
                let Some(permit) = self.pool.try_acquire() else {
                    break;
                };
                let Some(segment) =
                    split_largest_segment(&state, self.options.min_split_size, &durability_lock)
                else {
                    drop(permit);
                    break;
                };
                self.spawn_segment_thread(
                    &mut handles,
                    request.clone(),
                    probe.url.clone(),
                    part.clone(),
                    segment,
                    state.clone(),
                    abort.clone(),
                    durability_lock.clone(),
                    range_validator.clone(),
                    permit,
                );
            }

            if !preserve_old && last_resume_flush.elapsed() >= self.options.resume_flush_tick {
                self.save_resume_checkpoint(
                    request,
                    &part,
                    &resume,
                    &state,
                    &identity,
                    &durability_lock,
                );
                last_resume_flush = Instant::now();
            }

            if last_progress.elapsed() >= self.options.progress_tick {
                let elapsed_time = last_progress.elapsed();
                let downloaded = current_downloaded(&state).min(total);
                let elapsed = elapsed_time.as_secs_f64().max(0.001);
                let delta = downloaded.saturating_sub(last_bytes);
                let speed = ((downloaded.saturating_sub(last_bytes)) as f64 / elapsed) as u64;
                let segments = snapshot_segments(&state, elapsed_time)
                    .into_iter()
                    .map(segment_progress)
                    .collect();
                let file_connections = active_segments(&state);
                let waiting_for_global_connection =
                    file_connections == 0 && self.pool.active() >= self.pool.limit();
                last_bytes = downloaded;
                last_progress = Instant::now();
                self.emit_progress(
                    request,
                    candidate_index,
                    candidate_total,
                    downloaded,
                    Some(total),
                    speed,
                    file_connections,
                    true,
                    segments,
                );
                if waiting_for_global_connection {
                    health.reset_waiting_time();
                } else if let Some(action) = health.observe(
                    &health_config,
                    delta,
                    speed,
                    downloaded >= total,
                    has_next_candidate,
                ) {
                    abort.store(true, Ordering::Relaxed);
                    join_handles(handles);
                    self.finish_ranged_interruption(
                        preserve_old,
                        request,
                        &part,
                        &resume,
                        &state,
                        &identity,
                        &durability_lock,
                    );
                    return Err(candidate_health_error(action).into());
                }
            }

            thread::sleep(self.options.manager_tick);
        }

        join_handles(handles);
        if let Some(error) = first_segment_error(&state) {
            self.finish_ranged_interruption(
                preserve_old,
                request,
                &part,
                &resume,
                &state,
                &identity,
                &durability_lock,
            );
            return Err(error.into());
        }

        let publisher_digest = state.publisher_digest.as_ref()
            .and_then(|digest| digest.lock().ok())
            .map(|digest| format!("{:x}", digest.clone().finalize()));
        if let Err(error) = self.finalize_request_part(request, &part, Some(total), publisher_digest) {
            if [
                "sha1 check failed:",
                "sha256 check failed:",
                "sha512 check failed:",
                "size check failed:",
                "jar check failed:",
            ]
            .iter()
            .any(|prefix| error.starts_with(prefix))
            {
                if !preserve_old {
                    self.discard_resume_artifacts(&request.dest);
                }
                return Err(if used_saved_bytes {
                    RangedDownloadError::BadResume(error)
                } else {
                    RangedDownloadError::Other(error.into())
                });
            }
            self.finish_ranged_interruption(
                preserve_old,
                request,
                &part,
                &resume,
                &state,
                &identity,
                &durability_lock,
            );
            return Err(error.into());
        }
        self.discard_resume_artifacts(&request.dest);
        if let Some(proof) = publisher_checkpoint_path(request) {
            let _ = remove_resume_file(&proof);
        }
        reservation.commit();

        Ok(DownloadResult {
            request_id: request.id.clone(),
            dest: request.dest.clone(),
            url: probe.url.clone(),
            bytes: total,
            sha1: request.expected_sha1.clone(),
            ranged: true,
            max_file_connections_seen: state.max_connections_seen.load(Ordering::Relaxed),
        })
    }

    fn download_streaming(
        &self,
        request: &DownloadRequest,
        url: &str,
        total: Option<u64>,
        ranged: bool,
        candidate_index: usize,
        candidate_total: usize,
        has_next_candidate: bool,
        preserve_resume_artifacts: bool,
    ) -> Result<DownloadResult, CandidateAttemptError> {
        let _permit = self.pool.acquire(&self.cancel)?;
        download_fs::prepare_parent(&request.dest)?;
        let resume = download_fs::resume_path(&request.dest);
        download_fs::ensure_managed_path_safe(&resume)?;
        // 流式回退同样不能先覆写分片，再发现旧日志仍被占用。
        let preserve_resume_artifacts = preserve_resume_artifacts || remove_resume_file(&resume).is_err();
        let part = if preserve_resume_artifacts {
            download_fs::streaming_fallback_path(&request.dest)
        } else {
            download_fs::partial_path(&request.dest)
        };
        download_fs::ensure_managed_path_safe(&part)?;
        remove_resume_file(&part)?;
        let idle_timeout = effective_idle_timeout(
            self.options.read_timeout,
            self.options.candidate_no_progress_timeout,
        );

        let mut observed_url = None;
        let result: Result<_, TransferFailure> = self.runtime.block_on(async {
            let mut response = async_http::send_request(
                &self.http,
                request,
                url,
                None,
                idle_timeout,
                &self.cancel,
                None,
                "stream",
            )
            .await?;
            let final_url = response.url().to_string();
            observed_url = Some(final_url.clone());
            let mut publisher_digest = (request.publisher_digest_path.is_some()
                && response.url().scheme() == "https").then(Sha256::new);
            if !response.status().is_success() {
                return Err(TransferFailure::for_status(&response));
            }
            // 全量请求没有发送 Range，不能把响应片段的 Content-Length 当作文件长度。
            if response.status() == reqwest::StatusCode::PARTIAL_CONTENT
                || response.headers().contains_key(CONTENT_RANGE)
            {
                return Err("unexpected partial response for whole-file download".to_string().into());
            }

            let total = resolve_total(response.content_length(), total)?;
            let mut reservation = request.reserve_bytes(total.unwrap_or(0))?;
            let mut part_cleanup;
            let mut file =
                File::create(&part).map_err(|e| format!("create part file failed: {}", e))?;
            part_cleanup = TransientPartCleanup::new(part.clone());
            let mut downloaded = 0_u64;
            let mut last_progress = Instant::now();
            let mut last_bytes = 0_u64;
            let mut health = CandidateHealth::new(Instant::now());
            let health_config = self.candidate_health_config();
            let write_chunk_size = self.options.buffer_size.max(1);

            loop {
                if self.cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".to_string().into());
                }

                let Some(chunk) =
                    async_http::read_chunk(&mut response, idle_timeout, &self.cancel, "stream")
                        .await?
                else {
                    break;
                };

                for piece in chunk.chunks(write_chunk_size) {
                    let next_downloaded = downloaded
                        .checked_add(piece.len() as u64)
                        .ok_or_else(|| "stream size overflow".to_string())?;
                    // 无 Content-Length 的持续响应也必须在落盘前遵守声明大小。
                    if let Some(limit) = total {
                        if next_downloaded > limit {
                            return Err(format!(
                                "size check failed: expected {limit}, received at least {next_downloaded}"
                            ).into());
                        }
                    } else {
                        reservation.reserve(next_downloaded)?;
                    }
                    self.throttle.wait_for(piece.len(), &self.cancel)?;
                    file.write_all(piece)
                        .map_err(|e| format!("write failed: {}", e))?;
                    if let Some(digest) = &mut publisher_digest {
                        digest.update(piece);
                    }
                    downloaded = next_downloaded;
                }

                if last_progress.elapsed() >= self.options.progress_tick {
                    let elapsed_time = last_progress.elapsed();
                    let elapsed = elapsed_time.as_secs_f64().max(0.001);
                    let delta = downloaded.saturating_sub(last_bytes);
                    let speed = ((downloaded.saturating_sub(last_bytes)) as f64 / elapsed) as u64;
                    last_bytes = downloaded;
                    last_progress = Instant::now();
                    self.emit_progress(
                        request,
                        candidate_index,
                        candidate_total,
                        downloaded,
                        total,
                        speed,
                        1,
                        ranged,
                        Vec::new(),
                    );
                    if let Some(action) = health.observe(
                        &health_config,
                        delta,
                        speed,
                        total.map(|total| downloaded >= total).unwrap_or(false),
                        has_next_candidate,
                    ) {
                        let _ = fs::remove_file(&part);
                        return Err(candidate_health_error(action).into());
                    }
                }
            }

            drop(file);
            let publisher_digest = publisher_digest.map(|digest| format!("{:x}", digest.finalize()));
            self.finalize_request_part(request, &part, total, publisher_digest)?;
            part_cleanup.disarm();
            reservation.commit();
            if preserve_resume_artifacts {
                self.discard_resume_artifacts(&request.dest);
            }

            Ok(DownloadResult {
                request_id: request.id.clone(),
                dest: request.dest.clone(),
                url: final_url,
                bytes: downloaded,
                sha1: request.expected_sha1.clone(),
                ranged,
                max_file_connections_seen: 1,
            })
        });
        result.map_err(|error| error.with_observed_url(observed_url).into())
    }

    fn spawn_waiting_segments(
        &self,
        handles: &mut Vec<thread::JoinHandle<()>>,
        request: &DownloadRequest,
        url: &str,
        part: &Path,
        state: &Arc<FileRuntimeState>,
        abort: &Arc<AtomicBool>,
        durability_lock: &Arc<Mutex<()>>,
        range_validator: Option<&RangeIdentityValidator>,
        target_connections: usize,
    ) {
        loop {
            if abort.load(Ordering::Relaxed) || active_segments(state) >= target_connections {
                return;
            }
            let Some(segment) = next_waiting_segment(state) else {
                return;
            };
            let Some(permit) = self.pool.try_acquire() else {
                segment.mark_stopped();
                return;
            };
            self.spawn_segment_thread(
                handles,
                request.clone(),
                url.to_string(),
                part.to_path_buf(),
                segment,
                state.clone(),
                abort.clone(),
                durability_lock.clone(),
                range_validator.cloned(),
                permit,
            );
        }
    }

    fn spawn_segment_thread(
        &self,
        handles: &mut Vec<thread::JoinHandle<()>>,
        request: DownloadRequest,
        url: String,
        part: PathBuf,
        segment: Arc<Segment>,
        state: Arc<FileRuntimeState>,
        abort: Arc<AtomicBool>,
        durability_lock: Arc<Mutex<()>>,
        range_validator: Option<RangeIdentityValidator>,
        permit: ConnectionPermit,
    ) {
        update_max_connections_seen(&state);
        let http = self.http.clone();
        let runtime = self.runtime.clone();
        let throttle = self.throttle.clone();
        let cancel = self.cancel.clone();
        let options = self.options.clone();
        let failed_segment = segment.clone();
        let failed_abort = abort.clone();
        let worker = thread::Builder::new().spawn(move || {
            let _permit = permit;
            let result = run_segment_worker(
                http,
                runtime,
                request,
                url,
                part,
                segment.clone(),
                state.clone(),
                abort.clone(),
                cancel.clone(),
                throttle,
                durability_lock,
                range_validator,
                options,
            );
            match result {
                Ok(()) => segment.mark_stopped(),
                Err(error) => {
                    if error.message == "cancelled"
                        && (abort.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed))
                    {
                        segment.mark_stopped();
                    } else {
                        segment.fail(error);
                        abort.store(true, Ordering::Relaxed);
                    }
                }
            }
        });
        match worker {
            Ok(worker) => handles.push(worker),
            Err(error) => {
                failed_segment.fail(format!("创建下载分片线程失败：{error}"));
                failed_abort.store(true, Ordering::Relaxed);
            }
        }
    }

    fn emit_progress(
        &self,
        request: &DownloadRequest,
        candidate_index: usize,
        candidate_total: usize,
        downloaded: u64,
        total: Option<u64>,
        speed_bytes_per_sec: u64,
        file_connections: usize,
        ranged: bool,
        segments: Vec<SegmentProgress>,
    ) {
        (self.on_event)(DownloadEvent::Progress(DownloadProgress {
            request_id: request.id.clone(),
            file_index: self.file_index,
            file_total: self.file_total,
            candidate_index,
            candidate_total,
            downloaded,
            total,
            speed_bytes_per_sec,
            file_connections,
            global_connections: self.pool.active(),
            global_connection_limit: self.pool.limit(),
            ranged,
            segments,
        }));
    }

    fn emit_candidate_failed(
        &self,
        request: &DownloadRequest,
        candidate_index: usize,
        candidate_total: usize,
        url: &str,
        error: &str,
    ) {
        (self.on_event)(DownloadEvent::CandidateFailed {
            request_id: request.id.clone(),
            candidate_index,
            candidate_total,
            url: url.to_string(),
            error: error.to_string(),
        });
    }

    fn emit_candidate_skipped(
        &self,
        request: &DownloadRequest,
        candidate_index: usize,
        candidate_total: usize,
        url: &str,
        reason: &str,
    ) {
        (self.on_event)(DownloadEvent::CandidateSkipped {
            request_id: request.id.clone(),
            candidate_index,
            candidate_total,
            url: url.to_string(),
            reason: reason.to_string(),
        });
    }

    fn emit_source_cooling_down(
        &self,
        request: &DownloadRequest,
        url: &str,
        source_key: &str,
        remaining: Duration,
        reason: &str,
    ) {
        (self.on_event)(DownloadEvent::SourceCoolingDown {
            request_id: request.id.clone(),
            source_key: source_key.to_string(),
            url: url.to_string(),
            wait_seconds: remaining.as_secs(),
            reason: reason.to_string(),
        });
    }

    fn emit_candidate_retrying(
        &self,
        request: &DownloadRequest,
        candidate_index: usize,
        candidate_total: usize,
        url: &str,
        attempt: usize,
        reason: &str,
    ) {
        (self.on_event)(DownloadEvent::CandidateRetrying {
            request_id: request.id.clone(),
            candidate_index,
            candidate_total,
            url: url.to_string(),
            attempt,
            wait_seconds: if attempt == 0 {
                0
            } else {
                self.options.candidate_retry_delay.as_secs()
            },
            reason: reason.to_string(),
        });
    }

    fn should_retry_candidate(&self, error: &str, attempt: usize) -> bool {
        if attempt >= self.options.candidate_retry_attempts {
            return false;
        }

        let error = error.to_ascii_lowercase();
        if error.contains("sha1 check failed")
            || error.contains("jar check failed")
            || error.contains("size check failed")
            || error.contains("size mismatch")
            || error.contains("invalid header")
            || error.contains("empty destination")
            || error.contains("http status 400")
            || error.contains("http status 401")
            || error.contains("http status 403")
            || error.contains("http status 404")
        {
            return false;
        }

        error.contains("candidate failed")
            || error.contains("stalled")
            || error.contains("too slow")
            || error.contains("timed out")
            || error.contains("timeout")
            || error.contains("connection")
            || error.contains("request failed")
            || error.contains("read failed")
            || error.contains("ended early")
            || error.contains("retry exhausted")
            || error.contains("http status 408")
            || error.contains("http status 429")
            || error.contains("http status 500")
            || error.contains("http status 502")
            || error.contains("http status 503")
            || error.contains("http status 504")
            || error.contains("http status 522")
    }

    fn sleep_before_candidate_retry(&self) -> Result<(), String> {
        sleep_with_cancel(self.options.candidate_retry_delay, &self.cancel)
    }

    fn candidate_health_config(&self) -> CandidateHealthConfig {
        let low_speed_limit = match self.throttle.limit() {
            // 调度器已经遍历过候选源，重试时让仍有进展的慢速来源继续传输。
            _ if self.retry_attempt_offset > 0 => 0,
            Some(limit) if limit <= self.options.candidate_low_speed_limit => 0,
            _ => self.options.candidate_low_speed_limit,
        };
        CandidateHealthConfig {
            no_progress_timeout: self.options.candidate_no_progress_timeout,
            low_speed_limit,
            low_speed_window: self.options.candidate_low_speed_window,
        }
    }

    fn discard_resume_artifacts(&self, dest: &Path) {
        // 只有所有源都不能接断点时才清理，避免提前丢掉可续传的字节。
        let _ = fs::remove_file(download_fs::partial_path(dest));
        let _ = fs::remove_file(download_fs::resume_path(dest));
        let _ = fs::remove_file(download_fs::resume_temp_path(dest));
    }

    fn finish_ranged_interruption(
        &self,
        preserve_old: bool,
        request: &DownloadRequest,
        part: &Path,
        resume: &Path,
        state: &Arc<FileRuntimeState>,
        identity: &ResumeIdentity,
        durability_lock: &Arc<Mutex<()>>,
    ) {
        if preserve_old {
            return;
        }
        if request.allow_resume {
            self.save_resume_checkpoint(request, part, resume, state, identity, durability_lock);
        } else {
            self.discard_resume_artifacts(&request.dest);
        }
    }

    fn save_resume_checkpoint(
        &self,
        request: &DownloadRequest,
        part: &Path,
        resume: &Path,
        state: &Arc<FileRuntimeState>,
        identity: &ResumeIdentity,
        durability_lock: &Arc<Mutex<()>>,
    ) {
        if !request.allow_resume {
            return;
        }
        let proof = state.publisher_digest.as_ref().and_then(|_| publisher_checkpoint_path(request));
        let result = persist_resume_checkpoint(part, resume, state, identity, durability_lock, proof.as_deref());
        if let Err(error) = result {
            (self.on_event)(DownloadEvent::ResumeSaveFailed {
                request_id: request.id.clone(),
                dest: request.dest.clone(),
                error,
            });
        }
    }
}

fn persist_resume_checkpoint(
    part: &Path,
    resume: &Path,
    state: &Arc<FileRuntimeState>,
    identity: &ResumeIdentity,
    durability_lock: &Mutex<()>,
    publisher_checkpoint: Option<&Path>,
) -> Result<(), String> {
    let _guard = durability_lock
        .lock()
        .map_err(|_| "resume durability lock poisoned".to_string())?;
    // 游标只能在同一把锁内推进，先同步数据再发布对应的续传元数据。
    download_fs::sync_file_data(part)?;
    save_resume_state(resume, state, identity)?;
    if let (Some(path), Some(digest)) = (publisher_checkpoint, &state.publisher_digest) {
        let cursor = current_downloaded(state);
        if cursor > 0 {
            let digest = digest.lock()
                .map_err(|_| "无法读取发行源前缀摘要".to_string())?
                .clone()
                .finalize();
            let proof = PublisherPrefix {
                representation: publisher_representation(identity),
                cursor,
                digest: format!("{digest:x}"),
            };
            let bytes = serde_json::to_vec(&proof).map_err(|error| error.to_string())?;
            write_publisher_record(path, &bytes)?;
        }
    }
    Ok(())
}

fn run_segment_worker(
    http: reqwest::Client,
    runtime: Arc<tokio::runtime::Runtime>,
    request: DownloadRequest,
    url: String,
    part: PathBuf,
    segment: Arc<Segment>,
    state: Arc<FileRuntimeState>,
    abort: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    throttle: Arc<GlobalThrottle>,
    durability_lock: Arc<Mutex<()>>,
    range_validator: Option<RangeIdentityValidator>,
    options: DownloadEngineOptions,
) -> Result<(), TransferFailure> {
    for attempt in 0..=options.segment_retries {
        if abort.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string().into());
        }
        if segment.remaining() == 0 {
            segment.done.store(true, Ordering::Relaxed);
            return Ok(());
        }

        match download_segment_once(
            &http,
            &runtime,
            &request,
            &url,
            &part,
            &segment,
            &state,
            &abort,
            &cancel,
            &throttle,
            &durability_lock,
            range_validator.as_ref(),
            options.buffer_size,
            options.read_timeout,
        ) {
            Ok(()) => return Ok(()),
            Err(error) if attempt < options.segment_retries => {
                if error.message.contains("range not supported")
                    || (error.status.is_some() && error.is_source_pressure())
                {
                    return Err(error);
                }
                thread::sleep(std::time::Duration::from_millis(250 * (attempt as u64 + 1)));
            }
            Err(error) => return Err(error),
        }
    }

    Err("segment retry exhausted".to_string().into())
}

fn download_segment_once(
    http: &reqwest::Client,
    runtime: &tokio::runtime::Runtime,
    request: &DownloadRequest,
    url: &str,
    part: &Path,
    segment: &Segment,
    state: &FileRuntimeState,
    abort: &AtomicBool,
    cancel: &AtomicBool,
    throttle: &GlobalThrottle,
    durability_lock: &Mutex<()>,
    range_validator: Option<&RangeIdentityValidator>,
    buffer_size: usize,
    read_timeout: Duration,
) -> Result<(), TransferFailure> {
    let start = segment.cursor.load(Ordering::Relaxed);
    let end = segment.end.load(Ordering::Relaxed);
    if start > end {
        segment.done.store(true, Ordering::Relaxed);
        return Ok(());
    }
    let write_chunk_size = buffer_size.max(1);

    let mut observed_url = None;
    let result: Result<_, TransferFailure> = runtime.block_on(async {
        let label = format!("segment {}", segment.id);
        let mut response = async_http::send_range_request(
            http,
            request,
            url,
            (start, end),
            range_validator.map(RangeIdentityValidator::value),
            read_timeout,
            cancel,
            Some(abort),
            &label,
        )
        .await?;

        observed_url = Some(response.url().to_string());
        let status = response.status();
        if status.is_client_error() || status.is_server_error() {
            return Err(TransferFailure::for_status(&response));
        }
        if status != StatusCode::PARTIAL_CONTENT {
            return Err(format!("range not supported: status {status}").into());
        }
        if !request.has_expected_digest() && response.url().as_str() != url {
            return Err(
                "range identity changed: redirect changed the download address"
                    .to_string()
                    .into(),
            );
        }
        validate_segment_content_range(response.headers().get(CONTENT_RANGE), start, end, state.total)
            .map_err(|error| format!("range not supported: {}", error))?;
        if let Some(range_validator) = range_validator {
            range_validator.validate_response(response.headers())?;
        }

        download_fs::ensure_managed_path_safe(part)?;
        let file = OpenOptions::new()
            .write(true)
            .open(part)
            .map_err(|e| format!("open part file failed: {}", e))?;

        loop {
            if abort.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                return Err("cancelled".to_string().into());
            }

            let cursor = segment.cursor.load(Ordering::Relaxed);
            let current_end = segment.end.load(Ordering::Relaxed);
            if cursor > current_end {
                segment.done.store(true, Ordering::Relaxed);
                return Ok(());
            }

            let Some(chunk) = async_http::read_chunk_with_abort(
                &mut response,
                read_timeout,
                cancel,
                Some(abort),
                &label,
            )
            .await?
            else {
                break;
            };

            for piece in chunk.chunks(write_chunk_size) {
                if abort.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".to_string().into());
                }

                let cursor = segment.cursor.load(Ordering::Relaxed);
                let current_end = segment.end.load(Ordering::Relaxed);
                if cursor > current_end {
                    segment.done.store(true, Ordering::Relaxed);
                    return Ok(());
                }

                let allowance = (current_end - cursor + 1).min(piece.len() as u64) as usize;
                // 限速可能等待较久，不能持锁；写入前必须重读这期间可能缩短的边界。
                throttle.wait_for(allowance, cancel)?;
                let written = write_segment_piece(
                    &file, segment, &piece[..allowance], durability_lock, state.publisher_digest.as_ref(),
                )?;

                if written < piece.len() {
                    segment.done.store(true, Ordering::Relaxed);
                    return Ok(());
                }
            }
        }

        if segment.remaining() == 0 {
            segment.done.store(true, Ordering::Relaxed);
            Ok(())
        } else {
            Err(format!(
                "segment {} ended early at byte {}",
                segment.id,
                segment.cursor.load(Ordering::Relaxed)
            )
            .into())
        }
    });
    result.map_err(|error| error.with_observed_url(observed_url))
}

fn write_segment_piece(
    file: &File,
    segment: &Segment,
    piece: &[u8],
    durability_lock: &Mutex<()>,
    publisher_digest: Option<&Mutex<Sha256>>,
) -> Result<usize, String> {
    let _guard = durability_lock
        .lock()
        .map_err(|_| "resume durability lock poisoned".to_string())?;
    let cursor = segment.cursor.load(Ordering::Relaxed);
    let end = segment.end.load(Ordering::Relaxed);
    if cursor > end {
        return Ok(0);
    }
    let allowed = (end - cursor + 1).min(piece.len() as u64) as usize;
    download_fs::write_all_at(file, &piece[..allowed], cursor)
        .map_err(|error| format!("segment {} write failed: {}", segment.id, error))?;
    // 写入、摘要和游标在动态拆分共用的临界区内提交。
    if let Some(digest) = publisher_digest {
        digest.lock().map_err(|_| "无法更新发行源前缀摘要".to_string())?.update(&piece[..allowed]);
    }
    segment.record_write(allowed as u64);
    segment
        .cursor
        .store(cursor + allowed as u64, Ordering::Relaxed);
    Ok(allowed)
}

fn validate_segment_content_range(
    header: Option<&HeaderValue>,
    requested_start: u64,
    requested_end: u64,
    expected_total: u64,
) -> Result<(), String> {
    let value = header
        .ok_or_else(|| "missing Content-Range header".to_string())?
        .to_str()
        .map_err(|e| format!("invalid Content-Range header: {}", e))?;
    let range = parse_content_range(value)
        .ok_or_else(|| format!("invalid Content-Range header: {value}"))?;
    let start = range
        .start
        .ok_or_else(|| format!("Content-Range has no start byte: {value}"))?;
    let end = range
        .end
        .ok_or_else(|| format!("Content-Range has no end byte: {value}"))?;

    if start != requested_start {
        return Err(format!(
            "Content-Range start mismatch: requested {requested_start}, got {start}"
        ));
    }
    if end != requested_end {
        return Err(format!(
            "Content-Range end mismatch: requested {requested_end}, got {end}"
        ));
    }
    if let Some(total) = range.total {
        if total != expected_total {
            return Err(format!(
                "Content-Range total mismatch: expected {expected_total}, got {total}"
            ));
        }
    }

    Ok(())
}

fn candidate_health_error(action: CandidateHealthAction) -> String {
    match action {
        CandidateHealthAction::SwitchCandidate { reason } => {
            format!("switch candidate: {}", reason)
        }
        CandidateHealthAction::FailCandidate { reason } => {
            format!("candidate failed: {}", reason)
        }
    }
}

fn is_resume_probe_unavailable(error: &str) -> bool {
    error.contains("range probe did not return usable metadata")
        || [
            "http status 400",
            "http status 405",
            "http status 416",
            "http status 501",
        ]
        .into_iter()
        .any(|status| error.starts_with(status))
}

fn is_ranged_resume_unavailable(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.starts_with("range not supported:")
        || error.starts_with("range identity changed:")
        || error.contains("request failed")
        || error.contains("read failed")
        || error.contains("ended early")
        || error.contains("timed out")
        || error.contains("timeout")
        || error.contains("connection")
        || error.contains("http status")
        || error.contains("candidate failed")
        || error.contains("switch candidate")
}

pub(crate) fn is_local_terminal_error(error: &str) -> bool {
    // 本地文件、锁或分片线程故障会终止任务，内容不匹配仍可换源。
    let error = error.to_ascii_lowercase();
    [
        "create parent failed:",
        "create part file failed:",
        "open part file failed:",
        "read part metadata failed:",
        "preallocate part file failed:",
        " write failed:",
        "write failed:",
        "open part file for sync failed:",
        "sync part file failed:",
        "resume durability lock poisoned",
        "无法清理下载暂存文件",
        "创建下载分片线程失败",
        "destination path is a directory",
        "open for sha1 failed:",
        "open for digest failed:",
        "read for digest failed:",
        "backup old file failed:",
        "move part file failed:",
        "restore old file failed:",
        "restore part file failed:",
        "replacement backup",
        "restore interrupted replacement failed:",
    ]
    .iter()
    .any(|marker| error.contains(marker))
}

fn range_identity_validator(probe: &RangeProbe) -> Option<RangeIdentityValidator> {
    if let Some(etag) = probe.etag.as_deref() {
        return is_strong_etag(etag).then(|| RangeIdentityValidator::StrongEtag(etag.to_string()));
    }
    // 只有符合 HTTP 强日期条件的时间戳可以用于 If-Range。
    let value = probe.last_modified.as_ref()?;
    let modified = httpdate::parse_http_date(value).ok()?;
    let response_date = httpdate::parse_http_date(probe.date.as_deref()?).ok()?;
    (response_date.duration_since(modified).ok()? >= Duration::from_secs(60))
        .then(|| RangeIdentityValidator::LastModified(value.clone()))
}

fn read_publisher_digest(path: &Path) -> Option<String> {
    let mut digest = String::new();
    download_fs::open_stable_read(path).ok()?.take(65).read_to_string(&mut digest).ok()?;
    (digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(digest)
}

fn write_publisher_digest(path: &Path, digest: &str) -> Result<(), String> {
    write_publisher_record(path, digest.as_bytes())
}

fn write_publisher_record(path: &Path, data: &[u8]) -> Result<(), String> {
    download_fs::prepare_parent(path)?;
    let temporary = path.with_extension(format!("{:032x}.tmp", rand::random::<u128>()));
    download_fs::ensure_managed_path_safe(&temporary)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|error| error.to_string())?;
    let _cleanup = TransientPartCleanup::new(temporary.clone());
    let result = file.write_all(data).and_then(|()| file.sync_all());
    drop(file);
    result.map_err(|error| error.to_string())?;
    download_fs::replace_file_atomically(&temporary, path).map_err(|error| error.to_string())
}

#[derive(serde::Deserialize, serde::Serialize)]
struct PublisherPrefix {
    representation: String,
    cursor: u64,
    digest: String,
}

fn publisher_checkpoint_path(request: &DownloadRequest) -> Option<PathBuf> {
    let cache = request.publisher_digest_path.as_ref()?;
    let destination = Sha256::digest(request.dest.as_os_str().as_encoded_bytes());
    Some(cache.with_extension(format!("{destination:x}.resume")))
}

fn publisher_representation(identity: &ResumeIdentity) -> String {
    let mut digest = Sha256::new();
    digest.update(identity.total.to_le_bytes());
    for part in [
        identity.source_url.as_str(),
        identity.final_url.as_str(),
        identity.etag.as_deref().unwrap_or(""),
        identity.last_modified.as_deref().unwrap_or(""),
    ] {
        digest.update((part.len() as u64).to_le_bytes());
        digest.update(part.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

fn restore_publisher_prefix(
    request: &DownloadRequest,
    part: &Path,
    identity: &ResumeIdentity,
    cursor: u64,
    cancel: &AtomicBool,
) -> Result<Sha256, RangedDownloadError> {
    let read_proof = || -> Option<PublisherPrefix> {
        let path = publisher_checkpoint_path(request)?;
        let mut bytes = Vec::new();
        download_fs::open_stable_read(&path).ok()?.take(1025).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 1024 {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    };
    let Some(proof) = read_proof().filter(|proof| {
        proof.cursor == cursor && proof.representation == publisher_representation(identity)
            && proof.digest.len() == 64 && proof.digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) else {
        return Err(RangedDownloadError::BadResume("缺少可核验的续传前缀".to_string()));
    };
    let mut input = download_fs::open_stable_read(part)?.take(cursor);
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    while input.limit() > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string().into());
        }
        let count = input.read(&mut buffer)
            .map_err(|error| format!("read part for publisher digest failed: {error}"))?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    if input.limit() != 0 || format!("{:x}", digest.clone().finalize()) != proof.digest {
        return Err(RangedDownloadError::BadResume("续传的 Maven 文件前缀与已验证来源不符".to_string()));
    }
    Ok(digest)
}

fn has_resume_artifacts(dest: &Path) -> bool {
    download_fs::partial_path(dest).try_exists().unwrap_or(true)
        || download_fs::resume_path(dest).try_exists().unwrap_or(true)
}

fn remove_resume_file(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("无法清理下载暂存文件 {}：{error}", path.display())),
    }
}

fn remember_defer(
    wait_slot: &mut Option<Duration>,
    reasons: &mut Vec<String>,
    wait: Duration,
    reason: String,
) {
    let wait = wait.max(Duration::from_millis(250));
    *wait_slot = Some(wait_slot.map_or(wait, |current| current.min(wait)));
    if !reasons.iter().any(|item| item == &reason) {
        reasons.push(reason);
    }
}

fn summarize_defer_reasons(reasons: &[String], failures: &[String]) -> String {
    if !reasons.is_empty() {
        return reasons.join(" | ");
    }
    failures.join(" | ")
}

fn segment_progress(
    snapshot: crate::downloader::segment::SegmentRuntimeSnapshot,
) -> SegmentProgress {
    SegmentProgress {
        id: snapshot.id,
        start: snapshot.start,
        cursor: snapshot.cursor,
        end: snapshot.end,
        remaining: snapshot.remaining,
        speed_bytes_per_sec: snapshot.speed_bytes_per_sec,
        running: snapshot.running,
    }
}

#[cfg(windows)]
fn cache_has_no_sidecars(dest: &Path) -> bool {
    download_fs::managed_paths(dest).iter().enumerate().all(|(index, path)| {
        !path.file_name().is_some_and(super::manager::is_lock_name)
            && (index == 0 || fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound))
    })
}

fn validate_request(request: &DownloadRequest) -> Result<(), String> {
    if request.protocol != DownloadProtocol::Http {
        return Err("only http protocol is implemented in this standalone draft".to_string());
    }
    if request.candidates.is_empty() {
        return Err("no download candidates".to_string());
    }
    if let Some(size) = request.expected_size {
        request.check_size_limit(size)?;
    }
    if request.expected_sha512.as_deref().is_some_and(|value| {
        value.len() != 128 || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return Err("invalid expected sha512 digest".to_string());
    }
    if request.dest.as_os_str().is_empty() {
        return Err("empty destination path".to_string());
    }
    if request.dest.is_dir() {
        return Err(format!(
            "destination path is a directory: {}",
            request.dest.display()
        ));
    }
    Ok(())
}

fn dedupe_candidates(
    candidates: &[crate::downloader::request::DownloadCandidate],
) -> Vec<crate::downloader::request::DownloadCandidate> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for candidate in candidates {
        let url = candidate.url.trim();
        if !url.is_empty() && seen.insert(url.to_string()) {
            out.push(crate::downloader::request::DownloadCandidate {
                url: url.to_string(),
                label: candidate.label.clone(),
            });
        }
    }
    out
}

fn join_handles(handles: Vec<thread::JoinHandle<()>>) {
    for handle in handles {
        let _ = handle.join();
    }
}

fn sleep_with_cancel(duration: Duration, cancel: &AtomicBool) -> Result<(), String> {
    let started = Instant::now();
    while started.elapsed() < duration {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        let remaining = duration.saturating_sub(started.elapsed());
        thread::sleep(remaining.min(Duration::from_millis(250)));
    }
    Ok(())
}

fn effective_idle_timeout(read_timeout: Duration, no_progress_timeout: Duration) -> Duration {
    if no_progress_timeout.is_zero() {
        return read_timeout;
    }
    if read_timeout.is_zero() {
        return no_progress_timeout;
    }
    read_timeout.min(no_progress_timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn chunked_test_server(
        body: Vec<u8>,
        repeat_without_eof: bool,
    ) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/stream", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let server = thread::spawn(move || {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if server_stop.load(Ordering::Relaxed)
                            || started.elapsed() > Duration::from_secs(5)
                        {
                            return;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            };
            // Windows 接受的连接可能继承非阻塞模式，读取请求前恢复为带超时的阻塞模式。
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut headers = Vec::new();
            let mut byte = [0_u8; 1];
            while !headers.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                headers.push(byte[0]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            loop {
                if server_stop.load(Ordering::Relaxed)
                    || started.elapsed() > Duration::from_secs(10)
                {
                    return;
                }
                if !body.is_empty()
                    && (write!(stream, "{:X}\r\n", body.len()).is_err()
                        || stream.write_all(&body).is_err()
                        || stream.write_all(b"\r\n").is_err())
                {
                    return;
                }
                if !repeat_without_eof {
                    let _ = stream.write_all(b"0\r\n\r\n");
                    return;
                }
                // 持续发送合法块，不发结束块，避免回归仅靠 EOF 才发现超限。
                thread::sleep(Duration::from_millis(5));
            }
        });
        (url, stop, server)
    }

    fn streaming_test_task(cancel: Arc<AtomicBool>) -> FileTask {
        FileTask::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            Arc::new(tokio::runtime::Runtime::new().unwrap()),
            DownloadEngineOptions {
                read_timeout: Duration::from_secs(2),
                candidate_no_progress_timeout: Duration::from_secs(2),
                candidate_low_speed_limit: 0,
                buffer_size: 4,
                ..DownloadEngineOptions::default()
            },
            Arc::new(ConnectionPool::new(1)),
            Arc::new(GlobalThrottle::new(None)),
            Arc::new(SourceCooldowns::default()),
            cancel,
            Arc::new(|_| {}),
            0,
            1,
        )
    }

    #[test]
    fn retry_keeps_slow_source_without_relaxing_stall_timeout() {
        let mut task = streaming_test_task(Arc::new(AtomicBool::new(false)));
        task.options.candidate_low_speed_limit = 16 * 1024;
        assert_eq!(task.candidate_health_config().low_speed_limit, 16 * 1024);
        task.retry_attempt_offset = 1;
        let config = task.candidate_health_config();
        assert_eq!(config.low_speed_limit, 0);
        assert_eq!(config.no_progress_timeout, Duration::from_secs(2));
    }

    fn streaming_test_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "oaoi-stream-limit-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn maven缓存只接受相同来源的完整传输摘要() {
        use crate::downloader::DownloadCandidate;

        let root = streaming_test_root();
        let dest = root.join("library.bin");
        let cache = root.join("private");
        let part = download_fs::partial_path(&dest);
        let source = |url| {
            DownloadRequest::new("maven", vec![DownloadCandidate::new(url)], &dest)
                .with_expected_size(4)
                .require_digest_for_cache()
                .with_maven_cache(Some(&cache))
        };
        let request = source("https://maven.example.invalid/library.bin");
        let task = streaming_test_task(Arc::new(AtomicBool::new(false)));
        fs::write(&part, b"file").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"file"));
        task.finalize_request_part(&request, &part, Some(4), Some(digest)).unwrap();
        assert_eq!(task.verified_cached_size(&request, &dest).unwrap(), Some(4));
        let other = source("https://another.example.invalid/library.bin");
        assert_eq!(task.verified_cached_size(&other, &dest).unwrap(), None);
        fs::write(&dest, b"fake").unwrap();
        assert_eq!(task.verified_cached_size(&request, &dest).unwrap(), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn maven续传只把来源证据匹配的前缀计入缓存摘要() {
        let root = streaming_test_root();
        let dest = root.join("library.bin");
        let source = "https://maven.example.invalid/library.bin";
        let request = DownloadRequest::new(
            "maven-resume", vec![crate::downloader::DownloadCandidate::new(source)], &dest,
        ).with_expected_size(6).require_digest_for_cache().with_maven_cache(Some(&root.join("private")));
        let part = download_fs::partial_path(&dest);
        let resume = download_fs::resume_path(&dest);
        let identity = ResumeIdentity {
            source_url: source.to_owned(), final_url: source.to_owned(), total: 6,
            expected_sha1: None, expected_sha512: None, etag: Some("\"one\"".into()),
            last_modified: None,
        };
        download_fs::ensure_part_file(&part, 6).unwrap();
        let flag = AtomicBool::new(false);
        assert!(matches!(restore_publisher_prefix(&request, &part, &identity, 3, &flag),
            Err(RangedDownloadError::BadResume(_))));
        let segments = fresh_segments(6);
        let mut state = FileRuntimeState::new("maven-resume".into(), 6, segments.clone());
        state.publisher_digest = Some(Mutex::new(Sha256::new()));
        let state = Arc::new(state);
        let lock = Mutex::new(());
        let file = OpenOptions::new().write(true).open(&part).unwrap();
        write_segment_piece(&file, &segments[0], b"abc", &lock, state.publisher_digest.as_ref()).unwrap();
        drop(file);
        let proof = publisher_checkpoint_path(&request).unwrap();
        persist_resume_checkpoint(&part, &resume, &state, &identity, &lock, Some(&proof)).unwrap();
        fs::write(&part, b"baddef").unwrap();
        assert!(matches!(restore_publisher_prefix(&request, &part, &identity, 3, &flag),
            Err(RangedDownloadError::BadResume(_))));
        fs::write(&part, b"abcdef").unwrap();
        let mut digest = restore_publisher_prefix(&request, &part, &identity, 3, &flag).ok().unwrap();
        digest.update(b"def");
        let task = streaming_test_task(Arc::new(AtomicBool::new(false)));
        task.finalize_request_part(&request, &part, Some(6), Some(format!("{:x}", digest.finalize()))).unwrap();
        assert_eq!(task.verified_cached_size(&request, &dest).unwrap(), Some(6));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 断点日志被占用时取消备用写入仍保留原分片() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = streaming_test_root();
        let dest = root.join("library.bin");
        let part = download_fs::partial_path(&dest);
        let resume = download_fs::resume_path(&dest);
        fs::write(&part, b"old\0\0\0").unwrap();
        fs::write(&resume, b"old checkpoint").unwrap();
        let busy = OpenOptions::new().read(true).share_mode(0).open(&resume).unwrap();
        let request = DownloadRequest::new("locked", vec![], &dest);
        let probe = RangeProbe {
            source_url: "https://maven.example.invalid/library.bin".into(),
            url: "https://maven.example.invalid/library.bin".into(),
            total: Some(8), accepts_range: true, etag: Some("\"new\"".into()),
            last_modified: None, date: None,
        };
        let task = streaming_test_task(Arc::new(AtomicBool::new(true)));
        assert!(matches!(task.download_ranged(&request, &probe, 8, 0, 1, false, true),
            Err(RangedDownloadError::Other(error)) if error.message == "cancelled"));
        drop(busy);
        assert_eq!(fs::read(&part).unwrap(), b"old\0\0\0");
        assert_eq!(fs::read(&resume).unwrap(), b"old checkpoint");
        assert!(!download_fs::streaming_fallback_path(&dest).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 新下载地址取消时保留原有的可恢复分片和记录() {
        let root = streaming_test_root();
        let dest = root.join("library.bin");
        let part = download_fs::partial_path(&dest);
        let resume = download_fs::resume_path(&dest);
        fs::write(&part, b"old\0\0\0").unwrap();
        let identity = ResumeIdentity {
            source_url: "https://maven.example.invalid/library.bin".into(),
            final_url: "https://original.example.invalid/library.bin".into(),
            total: 6,
            expected_sha1: None,
            expected_sha512: None,
            etag: Some("\"old\"".into()),
            last_modified: None,
        };
        let state = Arc::new(FileRuntimeState::new(
            "original".into(), 6, vec![Arc::new(Segment::new(0, 0, 3, 5))],
        ));
        save_resume_state(&resume, &state, &identity).unwrap();
        let checkpoint = fs::read(&resume).unwrap();
        let request = DownloadRequest::new("new", vec![], &dest);
        let probe = RangeProbe {
            source_url: identity.source_url.clone(),
            url: "https://new.example.invalid/library.bin".into(),
            total: Some(6),
            accepts_range: true,
            etag: Some("\"new\"".into()),
            last_modified: None,
            date: None,
        };
        let task = streaming_test_task(Arc::new(AtomicBool::new(true)));
        let result = task.download_ranged(&request, &probe, 6, 0, 1, false, true);
        assert!(matches!(result, Err(RangedDownloadError::Other(error)) if error.message == "cancelled"));
        assert_eq!(fs::read(&part).unwrap(), b"old\0\0\0");
        assert_eq!(fs::read(&resume).unwrap(), checkpoint);
        assert!(!download_fs::streaming_fallback_path(&dest).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 缺摘要的依赖下载只发布通过归档校验的文件() {
        let root = streaming_test_root();
        let dest = root.join("library.jar");
        let request = DownloadRequest::new("legacy-jar", Vec::new(), &dest).with_jar_validation();
        let task = streaming_test_task(Arc::new(AtomicBool::new(false)));
        let mut jar = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        jar.start_file("mappings.tiny", zip::write::SimpleFileOptions::default())
            .unwrap();
        jar.write_all(b"mapping data").unwrap();
        let valid = jar.finish().unwrap().into_inner();
        fs::write(&dest, b"old file").unwrap();
        assert_eq!(task.verified_cached_size(&request, &dest).unwrap(), None);

        for (body, succeeds) in [
            (valid[..valid.len() - 15].to_vec(), false),
            (valid.clone(), true),
        ] {
            let (url, stop, server) = chunked_test_server(body, false);
            let result = task.download_streaming(&request, &url, None, false, 0, 1, false, false);
            stop.store(true, Ordering::Relaxed);
            server.join().unwrap();
            if succeeds {
                assert!(result.is_ok());
                assert_eq!(fs::read(&dest).unwrap(), valid);
                assert_eq!(
                    task.verified_cached_size(&request, &dest).unwrap(),
                    Some(valid.len() as u64)
                );
            } else {
                assert!(result
                    .unwrap_err()
                    .failure
                    .message
                    .contains("jar check failed"));
                assert_eq!(fs::read(&dest).unwrap(), b"old file");
            }
            assert!(!download_fs::partial_path(&dest).exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn streaming_rejects_oversize_without_waiting_for_eof_and_preserves_old_files() {
        for (preserve_resume, exact_size) in [(false, true), (true, true), (false, false)] {
            let root = streaming_test_root();
            let dest = root.join("file.bin");
            let partial = download_fs::partial_path(&dest);
            let resume = download_fs::resume_path(&dest);
            fs::write(&dest, b"old destination").unwrap();
            fs::write(&partial, b"old partial").unwrap();
            fs::write(&resume, b"old resume").unwrap();
            let (url, server_stop, server) = chunked_test_server(vec![0xa5; 8], true);
            let request = DownloadRequest::new("stream-limit", Vec::new(), dest.clone());
            let request = if exact_size {
                request.with_expected_size(8)
            } else {
                request.with_max_size(8)
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let task = streaming_test_task(cancel.clone());
            let (sender, receiver) = mpsc::channel();
            let worker = thread::spawn(move || {
                let result = task.download_streaming(
                    &request,
                    &url,
                    request.expected_size,
                    false,
                    0,
                    1,
                    false,
                    preserve_resume,
                );
                sender.send(result).unwrap();
            });
            let result = receiver.recv_timeout(Duration::from_secs(3));
            server_stop.store(true, Ordering::Relaxed);
            cancel.store(true, Ordering::Relaxed);
            worker.join().unwrap();
            server.join().unwrap();

            let error = result
                .expect("stream must fail before the server sends EOF")
                .unwrap_err()
                .failure
                .message;
            let message = if exact_size {
                "size check failed"
            } else {
                "超过限制"
            };
            assert!(error.contains(message), "{error}");
            assert_eq!(fs::read(&dest).unwrap(), b"old destination");
            assert!(!download_fs::streaming_fallback_path(&dest).exists());
            if preserve_resume {
                assert_eq!(fs::read(&partial).unwrap(), b"old partial");
                assert_eq!(fs::read(&resume).unwrap(), b"old resume");
            } else {
                assert!(!partial.exists());
                assert!(!resume.exists());
            }
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 无声明长度的流式下载保留成功额度并返还失败额度() {
        use crate::downloader::request::DownloadByteBudget;
        let root = streaming_test_root();
        let budget = Arc::new(DownloadByteBudget::new(11));
        let task = streaming_test_task(Arc::new(AtomicBool::new(false)));
        for (name, bytes, succeeds) in [
            ("first", 5, true),
            ("too-large", 7, false),
            ("last", 6, true),
        ] {
            let dest = root.join(name);
            let request = DownloadRequest::new(name, Vec::new(), &dest)
                .with_max_size(10)
                .with_byte_budget(budget.clone());
            let (url, stop, server) = chunked_test_server(vec![0xff; bytes], false);
            let result = task.download_streaming(&request, &url, None, false, 0, 1, false, false);
            stop.store(true, Ordering::Relaxed);
            server.join().unwrap();
            if succeeds {
                assert_eq!(result.unwrap().bytes, bytes as u64);
                assert_eq!(fs::metadata(&dest).unwrap().len(), bytes as u64);
            } else {
                assert!(result.unwrap_err().failure.message.contains("超过剩余容量"));
                assert!(!dest.exists());
            }
            assert!(!download_fs::partial_path(&dest).exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 分片下载在预分配前检查单文件和整批容量() {
        use crate::downloader::request::DownloadByteBudget;
        let root = streaming_test_root();
        let dest = root.join("range");
        let request = DownloadRequest::new("range", Vec::new(), &dest)
            .with_max_size(12)
            .with_byte_budget(Arc::new(DownloadByteBudget::new(10)));
        let probe = RangeProbe {
            source_url: String::new(),
            url: String::new(),
            total: None,
            accepts_range: true,
            etag: None,
            last_modified: None,
            date: None,
        };
        let task = streaming_test_task(Arc::new(AtomicBool::new(false)));
        for (total, expected_error) in [(13, "超过限制"), (11, "超过剩余容量")] {
            let result = task.download_ranged(&request, &probe, total, 0, 1, false, true);
            assert!(
                matches!(result, Err(RangedDownloadError::Other(error)) if error.message.contains(expected_error))
            );
            assert!(!download_fs::partial_path(&dest).exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn streaming_accepts_exact_unknown_and_empty_sizes() {
        for (expected_size, body) in [
            (Some(8), b"12345678".to_vec()),
            (None, b"unknown size content".to_vec()),
            (Some(0), Vec::new()),
        ] {
            let root = streaming_test_root();
            let dest = root.join("file.bin");
            let (url, server_stop, server) = chunked_test_server(body.clone(), false);
            let mut request = DownloadRequest::new("stream-valid", Vec::new(), dest.clone());
            request.expected_size = expected_size;
            let task = streaming_test_task(Arc::new(AtomicBool::new(false)));
            let result =
                task.download_streaming(&request, &url, expected_size, false, 0, 1, false, false);
            server_stop.store(true, Ordering::Relaxed);
            server.join().unwrap();
            assert_eq!(result.unwrap().bytes, body.len() as u64);
            assert_eq!(fs::read(&dest).unwrap(), body);
            assert!(!download_fs::partial_path(&dest).exists());
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn concurrent_split_write_and_checkpoint_preserve_resume_and_bytes() {
        let root = std::env::temp_dir().join(format!(
            "oaoi-split-resume-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let part = root.join("file.oaoi.part");
        let resume = root.join("file.oaoi.dl");
        let total = 1024 * 1024;
        let identity = ResumeIdentity {
            source_url: "https://example.com/file".to_string(),
            final_url: "https://example.com/file".to_string(),
            total,
            expected_sha1: None,
            expected_sha512: None,
            etag: Some("\"split-test\"".to_string()),
            last_modified: None,
        };
        let data = vec![0xa5; 4096];

        for round in 0..16 {
            File::create(&part).unwrap().set_len(total).unwrap();
            let state = Arc::new(FileRuntimeState::fresh(format!("split-{round}"), total));
            let durability_lock = Arc::new(Mutex::new(()));
            let original = state.segments.lock().unwrap()[0].clone();
            let first_split = split_largest_segment(&state, 4096, &durability_lock).unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let writer_part = part.clone();
            let writer_lock = durability_lock.clone();
            let writer_barrier = barrier.clone();
            let writer_data = data.clone();
            let writer = thread::spawn(move || {
                let file = OpenOptions::new().write(true).open(writer_part).unwrap();
                writer_barrier.wait();
                while write_segment_piece(&file, &original, &writer_data, &writer_lock, None).unwrap() > 0
                {
                    thread::yield_now();
                }
            });
            let file = OpenOptions::new().write(true).open(&part).unwrap();
            barrier.wait();
            let mut next = Some(first_split);
            let mut checkpoints = 0;
            while let Some(segment) = next {
                while write_segment_piece(&file, &segment, &data, &durability_lock, None).unwrap() > 0 {
                    thread::yield_now();
                }
                if checkpoints < 4 {
                    persist_resume_checkpoint(&part, &resume, &state, &identity, &durability_lock, None)
                        .unwrap();
                    let restored = load_resume_state(&resume, &part, &identity).unwrap();
                    let bytes = fs::read(&part).unwrap();
                    for restored_segment in restored {
                        let cursor = restored_segment.cursor.load(Ordering::Relaxed) as usize;
                        assert!(bytes[restored_segment.start as usize..cursor]
                            .iter()
                            .all(|byte| *byte == 0xa5));
                    }
                    checkpoints += 1;
                }
                next = split_largest_segment(&state, 4096, &durability_lock);
            }
            writer.join().unwrap();
            persist_resume_checkpoint(&part, &resume, &state, &identity, &durability_lock, None).unwrap();
            let restored = load_resume_state(&resume, &part, &identity).unwrap();
            assert_eq!(
                restored
                    .iter()
                    .map(|segment| segment.downloaded())
                    .sum::<u64>(),
                total
            );
            assert_eq!(fs::read(&part).unwrap(), vec![0xa5; total as usize]);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resume_metadata_is_not_published_before_part_sync() {
        let root = std::env::temp_dir().join(format!(
            "oaoi-resume-order-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let part = root.join("missing.oaoi.part");
        let resume = root.join("file.oaoi.dl");
        let state = Arc::new(FileRuntimeState::new(
            "resume-order".to_string(),
            10,
            fresh_segments(10),
        ));
        let identity = ResumeIdentity {
            source_url: "https://example.com/file".to_string(),
            final_url: "https://example.com/file".to_string(),
            total: 10,
            expected_sha1: Some("0123456789012345678901234567890123456789".to_string()),
            expected_sha512: None,
            etag: None,
            last_modified: None,
        };

        assert!(
            persist_resume_checkpoint(&part, &resume, &state, &identity, &Mutex::new(()), None).is_err()
        );
        assert!(!resume.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn range_validator_accepts_only_strong_last_modified_without_etag() {
        let mut probe = RangeProbe {
            source_url: "https://example.com/file".to_string(),
            url: "https://example.com/file".to_string(),
            total: Some(10),
            accepts_range: true,
            etag: None,
            last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT".to_string()),
            date: Some("Wed, 21 Oct 2015 07:29:00 GMT".to_string()),
        };
        assert!(matches!(
            range_identity_validator(&probe),
            Some(RangeIdentityValidator::LastModified(_))
        ));
        probe.etag = Some("W/\"weak\"".to_string());
        assert!(range_identity_validator(&probe).is_none());
        probe.etag = None;
        probe.date = Some("Wed, 21 Oct 2015 07:28:59 GMT".to_string());
        assert!(range_identity_validator(&probe).is_none());
    }

    #[test]
    fn remote_range_errors_use_streaming_fallback_but_local_errors_do_not() {
        assert!(is_ranged_resume_unavailable(
            "range not supported: status 200 OK"
        ));
        assert!(is_ranged_resume_unavailable(
            "range identity changed: expected old, got new"
        ));
        assert!(is_ranged_resume_unavailable(
            "segment 0 request failed: connection reset"
        ));
        assert!(is_ranged_resume_unavailable(
            "segment 0 ended early at byte 1024"
        ));
        assert!(!is_ranged_resume_unavailable(
            "segment 0 write failed: disk full"
        ));
        assert!(!is_ranged_resume_unavailable(
            "preallocate part file failed: disk full"
        ));
        assert!(!is_ranged_resume_unavailable(
            "sha1 check failed: expected abc, got def"
        ));
        assert!(!is_ranged_resume_unavailable(
            "move part file failed: access denied"
        ));
    }

    #[test]
    fn local_file_errors_are_terminal_for_candidate_dispatch() {
        assert!(is_local_terminal_error("segment 0 write failed: disk full"));
        assert!(!is_local_terminal_error(
            "sha1 check failed: expected abc, got def"
        ));
        assert!(!is_local_terminal_error(
            "size check failed: expected 10, got 8"
        ));
        assert!(is_local_terminal_error(
            "open for digest failed: access denied"
        ));
        assert!(is_local_terminal_error(
            "range probe failed: timeout; streaming fallback failed: read for digest failed: access denied"
        ));
        assert!(!is_local_terminal_error(
            "sha512 check failed: expected abc, got def"
        ));
        assert!(is_local_terminal_error(
            "move part file failed: access denied"
        ));
        assert!(is_local_terminal_error(
            "restore interrupted replacement failed: access denied"
        ));
        assert!(!is_local_terminal_error("request failed: connection reset"));
        assert!(!is_local_terminal_error(
            "http status 503 Service Unavailable"
        ));
    }
}
