
use crate::downloader::event::{DownloadEvent, DownloadOutcome, DownloadResult, EventHandler};
use crate::downloader::file_task::{FileTask, FileTaskAttempt};
use crate::downloader::options::{DownloadEngineOptions, MAX_SOURCE_WAIT_PER_TASK};
use crate::downloader::pool::ConnectionPool;
use crate::downloader::request::{DownloadRequest, DownloadSourcePolicy};
use crate::downloader::source_cooldown::SourceCooldowns;
use crate::downloader::throttle::GlobalThrottle;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
#[cfg(not(windows))]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
#[path = "destination_lock_windows.rs"]
mod destination_lock_windows;
#[cfg(windows)]
pub(crate) use destination_lock_windows::is_lock_name;

#[derive(Clone)]
pub struct DownloadManager {
    http: reqwest::Client,
    platform_cdn_http: Arc<OnceLock<Result<reqwest::Client, String>>>,
    modpack_http: Arc<OnceLock<Result<reqwest::Client, String>>>,
    runtime: Arc<tokio::runtime::Runtime>,
    options: DownloadEngineOptions,
    pool: Arc<ConnectionPool>,
    throttle: Arc<GlobalThrottle>,
    cooldowns: Arc<SourceCooldowns>,
    cancelled: Arc<AtomicBool>,
    cancel_tokens: Arc<Mutex<Vec<Weak<AtomicBool>>>>,
}

#[derive(Debug)]
pub(crate) enum DownloadOneError {
    Failed(String),
    Deferred(DeferredDownload),
}

#[derive(Debug)]
pub(crate) struct DeferredDownload {
    pub(crate) request: Box<DownloadRequest>,
    pub(crate) wait: Duration,
    pub(crate) reason: String,
}

#[derive(Debug)]
struct QueuedRequest {
    index: usize,
    request: DownloadRequest,
    available_at: Instant,
    remaining_source_wait: Duration,
    emit_started: bool,
}

#[derive(Debug)]
pub(crate) struct DestinationGuard {
    keys: Vec<DestinationKey>,
    registry: Arc<DestinationRegistry>,
    #[cfg(windows)]
    process_locks: Vec<destination_lock_windows::DestinationMutex>,
    #[cfg(windows)]
    shared_locks: Option<destination_lock_windows::SharedLocks>,
}

#[derive(Debug, Default)]
struct DestinationRegistry {
    active: Mutex<BTreeSet<DestinationKey>>,
    wake: Condvar,
}

impl Drop for DestinationGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            drop(self.shared_locks.take());
            self.process_locks.clear();
        }
        if let Ok(mut active) = self.registry.active.lock() {
            for key in &self.keys {
                active.remove(key);
            }
            self.registry.wake.notify_all();
        }
    }
}

fn process_destination_registry() -> Arc<DestinationRegistry> {
    static REGISTRY: OnceLock<Arc<DestinationRegistry>> = OnceLock::new();
    REGISTRY
        .get_or_init(|| Arc::new(DestinationRegistry::default()))
        .clone()
}

pub(crate) fn lock_destinations<'a>(
    destinations: impl IntoIterator<Item = &'a Path>,
    check_wait: impl FnMut() -> Result<(), String>,
) -> Result<DestinationGuard, String> {
    let destinations = destinations.into_iter().collect::<Vec<_>>();
    acquire_destinations(process_destination_registry(), &destinations, check_wait)
}

fn acquire_destinations(
    registry: Arc<DestinationRegistry>,
    destinations: &[&Path],
    mut check_wait: impl FnMut() -> Result<(), String>,
) -> Result<DestinationGuard, String> {
    let keys = destinations
        .iter()
        .flat_map(|path| destination_keys(path))
        .collect();
    let guard = acquire_destination_keys(registry, keys, &mut check_wait)?;
    #[cfg(windows)]
    let guard = {
        let mut guard = guard;
        guard.shared_locks = Some(destination_lock_windows::acquire_shared(destinations, check_wait)?);
        guard
    };
    Ok(guard)
}

fn acquire_destination_keys(
    registry: Arc<DestinationRegistry>,
    mut keys: Vec<DestinationKey>,
    mut check_wait: impl FnMut() -> Result<(), String>,
) -> Result<DestinationGuard, String> {
    check_wait()?;
    keys.sort_unstable();
    keys.dedup();
    let mut active = registry
        .active
        .lock()
        .map_err(|_| "destination lock poisoned".to_string())?;
    while keys.iter().any(|key| active.contains(key)) {
        check_wait()?;
        let (next, _) = registry
            .wake
            .wait_timeout(active, Duration::from_millis(200))
            .map_err(|_| "destination lock poisoned".to_string())?;
        active = next;
    }
    // 一次占用所有目标及其附属路径，避免多个事务按不同顺序等待。
    active.extend(keys.iter().cloned());
    drop(active);
    let guard = DestinationGuard {
        keys,
        registry,
        #[cfg(windows)]
        process_locks: Vec::new(),
        #[cfg(windows)]
        shared_locks: None,
    };
    #[cfg(windows)]
    let guard = {
        let mut guard = guard;
        guard.process_locks = destination_lock_windows::acquire(&guard.keys, &mut check_wait)?;
        guard
    };
    Ok(guard)
}

impl DownloadManager {
    pub fn with_options(options: DownloadEngineOptions) -> Result<Self, String> {
        let http = crate::downloader::async_http::build_client(options.connect_timeout)?;
        let runtime = build_download_runtime()?;
        Ok(Self::new_with_runtime(http, runtime, options))
    }

    pub fn with_options_and_pool(
        options: DownloadEngineOptions,
        pool: Arc<ConnectionPool>,
    ) -> Result<Self, String> {
        let http = crate::downloader::async_http::build_client(options.connect_timeout)?;
        let runtime = build_download_runtime()?;
        Ok(Self::new_with_runtime_and_pool(
            http, runtime, options, pool,
        ))
    }

    pub fn new(http: reqwest::Client, options: DownloadEngineOptions) -> Result<Self, String> {
        let runtime = build_download_runtime()?;
        Ok(Self::new_with_runtime(http, runtime, options))
    }

    pub fn new_with_runtime(
        http: reqwest::Client,
        runtime: tokio::runtime::Runtime,
        options: DownloadEngineOptions,
    ) -> Self {
        #[cfg(not(test))]
        let pool =
            crate::downloader::pool::process_connection_pool(options.max_global_connections.max(1));
        #[cfg(test)]
        let pool = Arc::new(ConnectionPool::new(options.max_global_connections.max(1)));
        Self::new_with_runtime_and_pool(http, runtime, options, pool)
    }

    pub fn new_with_runtime_and_pool(
        http: reqwest::Client,
        runtime: tokio::runtime::Runtime,
        options: DownloadEngineOptions,
        pool: Arc<ConnectionPool>,
    ) -> Self {
        let throttle = Arc::new(GlobalThrottle::new(options.global_speed_limit));
        #[cfg(not(test))]
        let cooldowns = crate::downloader::source_cooldown::process_source_cooldowns();
        #[cfg(test)]
        let cooldowns = Arc::new(SourceCooldowns::default());
        Self {
            http,
            platform_cdn_http: Arc::new(OnceLock::new()),
            modpack_http: Arc::new(OnceLock::new()),
            runtime: Arc::new(runtime),
            pool,
            throttle,
            cooldowns,
            cancelled: Arc::new(AtomicBool::new(false)),
            options,
            cancel_tokens: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn cancel_all(&self) {
        if let Ok(mut tokens) = self.cancel_tokens.lock() {
            // 全局状态和 token 注册共用临界区，防止取消扫描后插入未取消的新 token。
            self.cancelled.store(true, Ordering::Release);
            tokens.retain(|token| {
                if let Some(token) = token.upgrade() {
                    token.store(true, Ordering::Release);
                    true
                } else {
                    false
                }
            });
        } else {
            self.cancelled.store(true, Ordering::Release);
        }
        self.pool.wake_all();
    }

    pub fn set_global_speed_limit(&self, bytes_per_sec: Option<u64>) {
        self.throttle.set_limit(bytes_per_sec);
    }

    pub fn active_connections(&self) -> usize {
        self.pool.active()
    }

    pub fn max_global_connections(&self) -> usize {
        self.pool.limit()
    }

    pub fn download_one<F>(
        &self,
        request: DownloadRequest,
        on_event: F,
    ) -> Result<DownloadResult, String>
    where
        F: Fn(DownloadEvent) + Send + Sync + 'static,
    {
        self.download_one_with_source_wait(request, true, on_event)
            .map_err(|error| match error {
                DownloadOneError::Failed(error) => error,
                DownloadOneError::Deferred(deferred) => deferred.reason,
            })
    }

    pub(crate) fn download_one_with_source_wait<F>(
        &self,
        request: DownloadRequest,
        wait_for_source: bool,
        on_event: F,
    ) -> Result<DownloadResult, DownloadOneError>
    where
        F: Fn(DownloadEvent) + Send + Sync + 'static,
    {
        let handler: EventHandler = Arc::new(on_event);
        let cancel = self.new_cancel_token();
        let mut request = request;
        let mut emit_started = true;
        let mut remaining_source_wait = MAX_SOURCE_WAIT_PER_TASK;
        loop {
            let attempt = self.run_file_attempt(request, 0, 1, handler.clone(), cancel.clone(), emit_started);
            // 延迟重试期间释放目标锁。再次尝试会重新校验文件和已有断点。
            match attempt {
                FileTaskAttempt::Finished(result) => return Ok(result),
                FileTaskAttempt::Failed { error, .. } => {
                    return Err(DownloadOneError::Failed(error))
                }
                FileTaskAttempt::Deferred {
                    request: deferred,
                    wait,
                    reason,
                } => {
                    if deferred.next_candidate_wait().is_none() {
                        let error = format!("download deferred too many times: {reason}");
                        handler(DownloadEvent::FileFailed {
                            request_id: deferred.id.clone(),
                            dest: deferred.dest.clone(),
                            error: error.clone(),
                        });
                        return Err(DownloadOneError::Failed(error));
                    }
                    if !wait_for_source {
                        // 外层还要验证归档内容，由外层合并各候选的真实等待时间。
                        return Err(DownloadOneError::Deferred(DeferredDownload {
                            request: Box::new(deferred),
                            wait,
                            reason,
                        }));
                    }
                    emit_started = false;
                    let waited = if let Some(remaining) = remaining_source_wait.checked_sub(wait) {
                        remaining_source_wait = remaining;
                        sleep_with_cancel(wait, &cancel)
                    } else {
                        Err(source_wait_budget_error(&reason))
                    };
                    if let Err(error) = waited {
                        handler(DownloadEvent::FileFailed {
                            request_id: deferred.id.clone(),
                            dest: deferred.dest.clone(),
                            error: error.clone(),
                        });
                        return Err(DownloadOneError::Failed(error));
                    }
                    request = deferred;
                }
            }
        }
    }

    pub fn download_many<F>(
        &self,
        requests: Vec<DownloadRequest>,
        on_event: F,
    ) -> Vec<DownloadOutcome>
    where
        F: Fn(DownloadEvent) + Send + Sync + 'static,
    {
        let total = requests.len();
        if total == 0 {
            return Vec::new();
        }

        let handler: EventHandler = Arc::new(on_event);
        let cancel = self.new_cancel_token();
        let request_meta = requests
            .iter()
            .map(|request| (request.id.clone(), request.dest.clone()))
            .collect::<Vec<_>>();
        let mut outcomes: Vec<Option<DownloadOutcome>> = vec![None; total];
        let mut seen_destinations = BTreeMap::new();
        let mut queued = VecDeque::new();
        #[cfg(windows)]
        let mut path_keys = crate::instance::BatchTaskPathKeys::default();
        for (index, request) in requests.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            handler(DownloadEvent::FileQueued {
                request_id: request.id.clone(),
                file_index: index,
                file_total: total,
                dest: request.dest.clone(),
            });

            // 预检逐个辅助文件检查取消。工作线程取写锁时重新读取实际身份。
            let Some(dest_keys) = crate::downloader::fs::managed_paths(&request.dest)
                .iter()
                .map(|path| {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    #[cfg(windows)]
                    return Some(path_keys.key(path));
                    #[cfg(not(windows))]
                    return Some(destination_key(path));
                })
                .collect::<Option<Vec<_>>>()
            else {
                break;
            };
            if let Some(first_index) = dest_keys
                .iter()
                .find_map(|key| seen_destinations.get(key).copied())
            {
                let error = format!(
                    "destination or sidecar path conflicts with request #{}: {}",
                    first_index + 1,
                    request.dest.display()
                );
                handler(DownloadEvent::FileFailed {
                    request_id: request.id.clone(),
                    dest: request.dest.clone(),
                    error: error.clone(),
                });
                outcomes[index] = Some(DownloadOutcome::Failed {
                    request_id: request.id,
                    dest: request.dest,
                    error,
                });
                continue;
            }

            for key in dest_keys {
                seen_destinations.insert(key, index);
            }
            queued.push_back(QueuedRequest {
                index,
                request,
                available_at: Instant::now(),
                remaining_source_wait: MAX_SOURCE_WAIT_PER_TASK,
                emit_started: true,
            });
        }

        if queued.is_empty() || cancel.load(Ordering::Relaxed) {
            return finalize_outcomes(
                outcomes,
                &request_meta,
                &handler,
                cancel.load(Ordering::Relaxed),
                None,
            );
        }

        let worker_count = self.options.max_active_files.max(1).min(queued.len());
        let queue = Arc::new(Mutex::new(queued));
        let (tx, rx) = mpsc::channel();
        let mut worker_start_error = None;

        for _ in 0..worker_count {
            let manager = self.clone();
            let queue = queue.clone();
            let tx = tx.clone();
            let handler = handler.clone();
            let cancel = cancel.clone();

            let worker = thread::Builder::new().spawn(move || loop {
                let Some(next) = next_ready_request(&queue, &cancel) else {
                    break;
                };
                let QueuedRequest {
                    index,
                    request,
                    emit_started,
                    remaining_source_wait,
                    ..
                } = next;

                match manager.run_file_attempt(
                    request,
                    index,
                    total,
                    handler.clone(),
                    cancel.clone(),
                    emit_started,
                ) {
                    FileTaskAttempt::Finished(result) => {
                        let _ = tx.send((index, DownloadOutcome::Finished(result)));
                    }
                    FileTaskAttempt::Failed {
                        request_id,
                        dest,
                        error,
                    } => {
                        let _ = tx.send((
                            index,
                            DownloadOutcome::Failed {
                                request_id,
                                dest,
                                error,
                            },
                        ));
                    }
                    FileTaskAttempt::Deferred {
                        request,
                        wait,
                        reason,
                    } => {
                        let remaining_source_wait = remaining_source_wait.checked_sub(wait);
                        let error = if request.next_candidate_wait().is_none() {
                            Some(format!("download deferred too many times: {reason}"))
                        } else {
                            remaining_source_wait.is_none().then(|| source_wait_budget_error(&reason))
                        };
                        if let Some(error) = error {
                            handler(DownloadEvent::FileFailed {
                                request_id: request.id.clone(),
                                dest: request.dest.clone(),
                                error: error.clone(),
                            });
                            let _ = tx.send((
                                index,
                                DownloadOutcome::Failed {
                                    request_id: request.id,
                                    dest: request.dest,
                                    error,
                                },
                            ));
                        } else if let Some(remaining_source_wait) = remaining_source_wait {
                            let mut queue = queue.lock().unwrap();
                            queue.push_back(QueuedRequest {
                                index,
                                request,
                                available_at: Instant::now().checked_add(wait).unwrap_or_else(
                                    || Instant::now() + manager.options.candidate_retry_delay,
                                ),
                                remaining_source_wait,
                                emit_started: false,
                            });
                        }
                    }
                }
            });
            if let Err(error) = worker {
                worker_start_error = Some(format!("创建下载线程失败：{error}"));
                break;
            }
        }
        drop(tx);

        for (index, outcome) in rx {
            outcomes[index] = Some(outcome);
        }

        finalize_outcomes(
            outcomes,
            &request_meta,
            &handler,
            cancel.load(Ordering::Relaxed),
            worker_start_error.as_deref(),
        )
    }

    fn run_file(
        &self,
        request: DownloadRequest,
        file_index: usize,
        file_total: usize,
        handler: EventHandler,
    ) -> DownloadOutcome {
        let cancel = self.new_cancel_token();
        match self.run_file_attempt(
            request,
            file_index,
            file_total,
            handler.clone(),
            cancel,
            true,
        ) {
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
                handler(DownloadEvent::FileFailed {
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

    fn run_file_attempt(
        &self,
        request: DownloadRequest,
        file_index: usize,
        file_total: usize,
        handler: EventHandler,
        cancel: Arc<AtomicBool>,
        emit_started: bool,
    ) -> FileTaskAttempt {
        // 受限请求使用独立客户端，重定向在真正发送下一跳前验证。
        let restricted_client = match request.source_policy {
            DownloadSourcePolicy::General => None,
            DownloadSourcePolicy::PlatformCdn => Some(&self.platform_cdn_http),
            DownloadSourcePolicy::Modpack => Some(&self.modpack_http),
        };
        let http = if let Some(client) = restricted_client {
            match client.get_or_init(|| {
                crate::downloader::async_http::build_client_with_source_policy(
                    self.options.connect_timeout,
                    request.source_policy,
                )
            }) {
                Ok(client) => client.clone(),
                Err(error) => {
                    handler(DownloadEvent::FileFailed {
                        request_id: request.id.clone(),
                        dest: request.dest.clone(),
                        error: error.clone(),
                    });
                    return FileTaskAttempt::Failed {
                        request_id: request.id,
                        dest: request.dest,
                        error: error.clone(),
                    };
                }
            }
        } else {
            self.http.clone()
        };
        let mut task = FileTask::new(
            http,
            self.runtime.clone(),
            self.options.clone(),
            self.pool.clone(),
            self.throttle.clone(),
            self.cooldowns.clone(),
            cancel,
            handler,
            file_index,
            file_total,
        );
        task.run_attempt(request, emit_started)
    }

    fn new_cancel_token(&self) -> Arc<AtomicBool> {
        let Ok(mut tokens) = self.cancel_tokens.lock() else {
            // 注册表损坏时直接取消，避免产生无法被 cancel_all 管理的下载任务。
            return Arc::new(AtomicBool::new(true));
        };
        let token = Arc::new(AtomicBool::new(self.cancelled.load(Ordering::Acquire)));
        tokens.retain(|token| token.upgrade().is_some());
        tokens.push(Arc::downgrade(&token));
        token
    }

    #[cfg(test)]
    fn acquire_destination(
        &self,
        dest: &Path,
        cancel: &AtomicBool,
    ) -> Result<DestinationGuard, String> {
        lock_destinations([dest], || {
            if cancel.load(Ordering::Relaxed) {
                Err("download cancelled".to_string())
            } else {
                Ok(())
            }
        })
    }
}

fn finalize_outcomes(
    outcomes: Vec<Option<DownloadOutcome>>,
    request_meta: &[(String, PathBuf)],
    handler: &EventHandler,
    cancelled: bool,
    worker_start_error: Option<&str>,
) -> Vec<DownloadOutcome> {
    outcomes
        .into_iter()
        .enumerate()
        .map(|(index, outcome)| {
            outcome.unwrap_or_else(|| {
                let (request_id, dest) = request_meta
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| (String::new(), Default::default()));
                let error = if cancelled {
                    "download cancelled".to_string()
                } else {
                    worker_start_error
                        .unwrap_or("download worker ended without result")
                        .to_string()
                };
                handler(DownloadEvent::FileFailed {
                    request_id: request_id.clone(),
                    dest: dest.clone(),
                    error: error.clone(),
                });
                DownloadOutcome::Failed {
                    request_id,
                    dest,
                    error,
                }
            })
        })
        .collect()
}

pub(crate) type DestinationKey = String;

pub(crate) fn destination_key(dest: &Path) -> DestinationKey {
    #[cfg(windows)]
    {
        crate::instance::normalized_path_task_key(dest)
    }
    #[cfg(not(windows))]
    {
        let absolute = if dest.is_absolute() {
            dest.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|dir| dir.join(dest))
                .unwrap_or_else(|_| dest.to_path_buf())
        };
        let normalized = normalize_path_lexically(&absolute);
        let normalized = canonicalize_existing_prefix(&normalized).unwrap_or(normalized);
        normalized.to_string_lossy().replace('/', "\\")
    }
}

pub(crate) fn same_destination(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    if let (Ok(left), Ok(right)) = (left.canonicalize(), right.canonicalize()) {
        // 现存文件保留真实名称，避免合并 Windows 大小写敏感目录中的独立文件。
        return left == right;
    }
    destination_key(left) == destination_key(right)
}

fn destination_keys(dest: &Path) -> Vec<DestinationKey> {
    crate::downloader::fs::managed_paths(dest)
        .iter()
        .map(|path| destination_key(path))
        .collect()
}

#[cfg(not(windows))]
fn canonicalize_existing_prefix(path: &Path) -> Option<PathBuf> {
    let mut cursor = path;
    let mut missing = Vec::new();
    loop {
        match std::fs::canonicalize(cursor) {
            Ok(mut resolved) => {
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return Some(normalize_path_lexically(&resolved));
            }
            Err(_) => {
                missing.push(cursor.file_name()?.to_os_string());
                cursor = cursor.parent()?;
            }
        }
    }
}

#[cfg(not(windows))]
fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
        }
    }
    out
}

fn build_download_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .thread_name("oaoi-downloader-io")
        .build()
        .map_err(|e| format!("build download runtime failed: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::request::DownloadCandidate;
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tiny_http::{Header, Response, Server, StatusCode};

    #[test]
    fn destination_key_normalizes_dot_segments() {
        let base = std::env::current_dir().unwrap().join("target");
        let direct = base.join("oaoi-download-test.bin");
        let dotted = base
            .join(".")
            .join("nested")
            .join("..")
            .join("oaoi-download-test.bin");

        assert_eq!(destination_key(&direct), destination_key(&dotted));
    }

    #[test]
    fn destination_keys_cover_sidecar_collisions() {
        let dest = unique_test_dest("sidecar-keys");
        let sidecar = crate::downloader::fs::partial_path(&dest);
        let first = destination_keys(&dest);
        let second = destination_keys(&sidecar);

        assert!(first.iter().any(|key| second.contains(key)));
        #[cfg(windows)]
        {
            let mut cache = crate::instance::BatchTaskPathKeys::default();
            for path in [dest, sidecar] {
                let cached = crate::downloader::fs::managed_paths(&path)
                    .iter().map(|path| cache.key(path)).collect::<Vec<_>>();
                assert_eq!(cached, destination_keys(&path));
            }
        }
    }

    #[test]
    fn 批量预检取消后停止排队并返回所有任务终态() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let requests = (0..3).map(|index| {
            DownloadRequest::new(
                format!("id-{index}"),
                vec![DownloadCandidate::new("http://127.0.0.1:1/offline")],
                unique_test_dest("cancel-preflight"),
            )
        }).collect();
        let queue_count = Arc::new(AtomicUsize::new(0));
        let counts = Arc::clone(&queue_count);
        let cancelling = manager.clone();
        let outcomes = manager.download_many(requests, move |event| {
            if matches!(event, DownloadEvent::FileQueued { .. }) {
                counts.fetch_add(1, Ordering::Relaxed);
                cancelling.cancel_all();
            }
        });
        assert_eq!(queue_count.load(Ordering::Relaxed), 1);
        assert_eq!(outcomes.len(), 3);
        assert!(outcomes.iter().all(|outcome| matches!(
            outcome,
            DownloadOutcome::Failed { error, .. } if error == "download cancelled"
        )));
    }

    #[cfg(windows)]
    #[test]
    fn 完整摘要命中不等待下载目标写锁() {
        let fixture = crate::windows_paths::test_support::LongPathDirectory::with_minimum_length(
            "cached-read", 0,
        );
        let dest = fixture.path.join("object");
        fs::write(&dest, b"verified cache").unwrap();
        let guard = lock_destinations([dest.as_path()], || Ok(())).unwrap();
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let request = DownloadRequest::new("verified-cache", vec![
            DownloadCandidate::new("https://unused.example.invalid/file")
        ], &dest)
            .with_expected_size(14)
            .with_expected_sha1(sha1_smol::Sha1::from(b"verified cache".as_slice()).digest().to_string());
        let (sent, received) = mpsc::channel();
        let worker = thread::spawn(move || {
            sent.send(manager.download_one(request, |_| {})).ok();
        });
        let cached = received.recv_timeout(Duration::from_secs(3));
        drop(guard);
        worker.join().unwrap();
        let cached = cached.expect("完整缓存应当在写锁释放前返回").unwrap();
        assert!(cached.url.is_empty());
        assert_eq!(cached.bytes, 14);
    }

    #[cfg(windows)]
    #[test]
    fn 缺少写权限的共享目录只复用已通过摘要的资源() {
        use crate::windows_paths::test_support::{LongPathDirectory, unc_alias};
        use std::os::windows::process::CommandExt;
        let fixture = LongPathDirectory::with_minimum_length("download-readonly", 0);
        let dir = fixture.path.join("private-cache");
        fs::create_dir(&dir).unwrap();
        let file = dir.join("object");
        fs::write(&file, b"asset").unwrap();
        let alias = unc_alias(&dir).unwrap_or_else(|| dir.clone());
        let resource = alias.join("object");
        let set = std::process::Command::new("icacls.exe")
            .arg(&dir).args(["/deny", "*S-1-1-0:(WD)"]).creation_flags(0x08000000).output().unwrap();
        if !set.status.success() { return; }
        struct Restore(std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                // 只恢复本测试新建子目录上的拒绝条目，不修改上级和用户的权限。
                assert!(std::process::Command::new("icacls.exe").arg(&self.0)
                    .args(["/remove:d", "*S-1-1-0"]).creation_flags(0x08000000).output().unwrap().status.success());
            }
        }
        let _restore = Restore(dir.clone());
        assert!(fs::File::create(alias.join("no-write")).is_err());
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let make = |digest: &str| DownloadRequest::new("readonly", vec![
            DownloadCandidate::new("http://127.0.0.1:1/offline")], resource.clone()).with_expected_sha1(digest);
        let expected = sha1_smol::Sha1::from(b"asset".as_slice()).digest().to_string();
        assert!(manager.download_one(make(&expected), |_| {}).unwrap().url.is_empty());
        assert!(manager.download_one(make(&"0".repeat(40)), |_| {}).is_err());
        assert_eq!(fs::read(&resource).unwrap(), b"asset");
        eprintln!("已验证禁止创建文件的缓存目录按 SHA-1 复用");
    }

    #[cfg(windows)]
    #[test]
    fn 共享下载目标在另一个进程中也互斥() {
        const CHILD_KEY: &str = "OAOI_DESTINATION_LOCK_TEST_KEY";
        if let Ok(key) = std::env::var(CHILD_KEY) {
            let mut checks = 0;
            let result =
                acquire_destination_keys(process_destination_registry(), vec![key], || {
                    checks += 1;
                    if checks > 2 {
                        Err("锁等待已取消".to_string())
                    } else {
                        Ok(())
                    }
                });
            assert_eq!(result.unwrap_err(), "锁等待已取消");
            return;
        }

        let key = format!("{}-{}", std::process::id(), rand::random::<u64>());
        let acquire = || {
            acquire_destination_keys(process_destination_registry(), vec![key.clone()], || Ok(()))
        };
        let guard = acquire().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "downloader::manager::tests::共享下载目标在另一个进程中也互斥",
            ])
            .env(CHILD_KEY, &key)
            .output()
            .unwrap();
        assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stdout));
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        drop(guard);
        assert!(acquire().is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn windows_首次下载的_unicode_大小写及辅助文件共用目标键() {
        let parent = unique_test_dest("unicode-keys");
        let upper = parent.join("Ä.jar");
        let lower = parent.join("ä.jar");
        assert!(!parent.exists());
        assert_eq!(destination_keys(&upper), destination_keys(&lower));
        assert_ne!(
            destination_key(&upper),
            destination_key(&parent.join("A.jar"))
        );
        // 序数比较不把语言学等价的多字符名称合并为同一个文件。
        assert_ne!(
            destination_key(&parent.join("ß.jar")),
            destination_key(&parent.join("ss.jar"))
        );
        let mut seen = BTreeMap::new();
        for key in destination_keys(&upper) {
            seen.insert(key, 0usize);
        }
        assert!(destination_keys(&lower)
            .iter()
            .all(|key| seen.contains_key(key)));
    }

    #[cfg(windows)]
    #[test]
    fn windows_unicode_别名在不同下载器之间仍等待目标锁() {
        let parent = unique_test_dest("unicode-lock");
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let other = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let guard = manager
            .acquire_destination(&parent.join("Ä.jar"), &cancel)
            .unwrap();
        let lower_sidecar = crate::downloader::fs::partial_path(&parent.join("ä.jar"));
        let (tx, rx) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let _guard = other
                .acquire_destination(&lower_sidecar, &AtomicBool::new(false))
                .unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(guard);
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn cancel_all_cancels_future_tokens() {
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let active = manager.new_cancel_token();

        manager.cancel_all();

        assert!(active.load(Ordering::Relaxed));
        assert!(manager.new_cancel_token().load(Ordering::Relaxed));
    }

    #[test]
    fn cancel_all_and_token_registration_are_atomic() {
        let manager =
            Arc::new(DownloadManager::with_options(DownloadEngineOptions::default()).unwrap());
        let worker_count = 64_usize;
        let barrier = Arc::new(std::sync::Barrier::new(worker_count + 2));
        let mut workers = Vec::new();

        for _ in 0..worker_count {
            let manager = manager.clone();
            let barrier = barrier.clone();
            workers.push(thread::spawn(move || {
                barrier.wait();
                manager.new_cancel_token()
            }));
        }

        let cancel_manager = manager.clone();
        let cancel_barrier = barrier.clone();
        let canceller = thread::spawn(move || {
            cancel_barrier.wait();
            cancel_manager.cancel_all();
        });
        barrier.wait();
        canceller.join().unwrap();

        for worker in workers {
            let token = worker.join().unwrap();
            assert!(token.load(Ordering::Acquire));
        }
    }

    #[test]
    fn managers_keep_cooldowns_isolated_in_tests() {
        let first = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let second = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();

        assert!(!Arc::ptr_eq(&first.cooldowns, &second.cooldowns));
    }

    #[test]
    fn manager_options_do_not_overwrite_shared_pool_limit() {
        let pool = Arc::new(ConnectionPool::new(64));
        let mut first_options = DownloadEngineOptions::default();
        first_options.max_global_connections = 16;
        let mut second_options = DownloadEngineOptions::default();
        second_options.max_global_connections = 32;

        let _first = DownloadManager::with_options_and_pool(first_options, pool.clone()).unwrap();
        let _second = DownloadManager::with_options_and_pool(second_options, pool.clone()).unwrap();

        assert_eq!(pool.limit(), 64);
    }

    #[test]
    fn destination_guard_waits_across_managers_without_connection_permit() {
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let other = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let dest = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("oaoi-active-destination-test.bin");
        let cancel = Arc::new(AtomicBool::new(false));
        let guard = manager.acquire_destination(&dest, &cancel).unwrap();
        let (tx, rx) = mpsc::channel();
        let waiter_dest = crate::downloader::fs::resume_path(&dest);
        let waiter_cancel = cancel.clone();
        let waiter = thread::spawn(move || {
            let _guard = other
                .acquire_destination(&waiter_dest, &waiter_cancel)
                .unwrap();
            tx.send(other.active_connections()).unwrap();
        });

        assert!(rx.recv_timeout(Duration::from_millis(250)).is_err());
        assert_eq!(manager.active_connections(), 0);
        drop(guard);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
        waiter.join().unwrap();
    }

    #[test]
    fn download_one_uses_ranged_local_http() {
        let body = b"abcdefghijklmnopqrstuvwxyz".to_vec();
        let (url, handle) = spawn_ranged_server(body.clone(), 2, true);
        let dest = unique_test_dest("ranged");
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "ranged-http-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let result = manager.download_one(request, |_| {}).unwrap();

        assert!(result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), body);
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn download_one_requests_whole_file_without_digest_or_validator() {
        let body = b"one complete representation".to_vec();
        let (url, handle) = spawn_ranged_server(body.clone(), 2, false);
        let dest = unique_test_dest("range-without-validator");
        let manager = DownloadManager::with_options(DownloadEngineOptions {
            source_probe_bytes: 1,
            ..DownloadEngineOptions::default()
        })
        .unwrap();
        let request = DownloadRequest::new(
            "range-without-validator-test",
            vec![DownloadCandidate::new(url)],
            &dest,
        )
        .with_expected_size(body.len() as u64);

        let result = manager.download_one(request, |_| {}).unwrap();

        assert!(!result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), body);
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn download_one_rejects_wrong_content_range_local_http() {
        let body = b"wrong content range should not be accepted".to_vec();
        let (url, handle) = spawn_wrong_content_range_server(body.clone());
        let dest = unique_test_dest("wrong-content-range");
        let part = crate::downloader::fs::partial_path(&dest);
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "wrong-content-range-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let error = manager.download_one(request, |_| {}).unwrap_err();

        assert!(error.contains("Content-Range start mismatch"));
        assert!(!dest.exists());
        let _ = fs::remove_file(part);
        handle.join().unwrap();
    }

    #[test]
    fn download_one_rejects_short_content_range_with_long_body_local_http() {
        let body = b"short content range must not accept a longer body".to_vec();
        let (url, handle) = spawn_short_content_range_server(body.clone());
        let dest = unique_test_dest("short-content-range");
        let part = crate::downloader::fs::partial_path(&dest);
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "short-content-range-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let error = manager.download_one(request, |_| {}).unwrap_err();

        assert!(error.contains("Content-Range end mismatch"));
        assert!(!dest.exists());
        let _ = fs::remove_file(part);
        handle.join().unwrap();
    }

    #[test]
    fn download_one_keeps_real_segment_error_when_other_segments_cancel() {
        let body = (0..128).collect::<Vec<u8>>();
        let (url, handle) = spawn_abort_preserves_error_server(body.clone());
        let dest = unique_test_dest("multi-segment-error");
        let part = crate::downloader::fs::partial_path(&dest);
        let resume = crate::downloader::fs::resume_path(&dest);
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 2;
        options.max_connections_per_file = 2;
        options.min_split_size = 1;
        options.slow_start_interval = Duration::ZERO;
        options.manager_tick = Duration::from_millis(5);
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "multi-segment-error-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let error = manager.download_one(request, |_| {}).unwrap_err();

        assert!(
            error.contains("Content-Range start mismatch"),
            "实际错误: {error}"
        );
        assert!(!error.contains("cancelled"));
        assert!(!dest.exists());
        assert!(part.exists());
        assert!(resume.exists());
        let _ = fs::remove_file(part);
        let _ = fs::remove_file(resume);
        handle.join().unwrap();
    }

    #[test]
    fn 内容校验失败会尝试下一来源并清理损坏数据() {
        let body = b"verified content from the second source".to_vec();
        let damaged = vec![b'x'; body.len()];
        let (first_url, first_handle) = spawn_streaming_server(damaged, 2);
        let (second_url, second_requests, second_handle) =
            spawn_optional_streaming_server(body.clone());
        let dest = unique_test_dest("local-error-stops-candidates");
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "local-error-stops-candidates-test",
            vec![
                DownloadCandidate::new(first_url),
                DownloadCandidate::new(second_url),
            ],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64)
        .with_expected_sha1(sha1_smol::Sha1::from(body.as_slice()).digest().to_string());

        manager.download_one(request, |_| {}).unwrap();

        assert!(second_requests.load(Ordering::Relaxed) > 0);
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!crate::downloader::fs::partial_path(&dest).exists());
        assert!(!crate::downloader::fs::resume_path(&dest).exists());
        fs::remove_file(dest).unwrap();
        first_handle.join().unwrap();
        second_handle.join().unwrap();
    }

    #[test]
    fn download_one_falls_back_to_streaming_local_http() {
        let body = b"streaming fallback body".to_vec();
        let (url, handle) = spawn_streaming_server(body.clone(), 2);
        let dest = unique_test_dest("streaming");
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "streaming-http-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let result = manager.download_one(request, |_| {}).unwrap();

        assert!(!result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), body);
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn 全量下载遇到部分响应时尝试下一个来源() {
        for status in [200, 206] {
            let first = Server::http("127.0.0.1:0").unwrap();
            let first_url = format!("http://{}", first.server_addr());
            let first_handle = thread::spawn(move || {
                for index in 0..2 {
                    let request = first.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
                    let mut response = Response::from_data(b"part".to_vec());
                    if index == 1 {
                        response = response
                            .with_status_code(StatusCode(status))
                            .with_header(header("Content-Range", "bytes 0-3/9"));
                    }
                    request.respond(response).unwrap();
                }
            });
            let body = b"full body".to_vec();
            let (second_url, second_handle) = spawn_streaming_server(body.clone(), 2);
            let dest = unique_test_dest("reject-stream-partial");
            let options = DownloadEngineOptions {
                max_global_connections: 1,
                max_connections_per_file: 1,
                candidate_retry_attempts: 0,
                ..DownloadEngineOptions::default()
            };
            let manager = DownloadManager::with_options(options).unwrap();
            let request = DownloadRequest::new(
                "reject-stream-partial",
                vec![
                    DownloadCandidate::new(first_url),
                    DownloadCandidate::new(second_url),
                ],
                dest.clone(),
            );
            manager.download_one(request, |_| {}).unwrap();

            assert_eq!(fs::read(&dest).unwrap(), body);
            assert!(!crate::downloader::fs::partial_path(&dest).exists());
            fs::remove_file(dest).unwrap();
            first_handle.join().unwrap();
            second_handle.join().unwrap();
        }
    }

    #[test]
    fn download_streaming_removes_stale_resume_file() {
        let body = b"streaming clears stale resume".to_vec();
        let (url, handle) = spawn_streaming_server(body.clone(), 2);
        let dest = unique_test_dest("streaming-stale-resume");
        let resume = crate::downloader::fs::resume_path(&dest);
        fs::write(&resume, b"stale resume").unwrap();
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "streaming-stale-resume-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64)
        .without_resume();

        let result = manager.download_one(request, |_| {}).unwrap();

        assert!(!result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!resume.exists());
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn 损坏的已存断点会从同一个来源重下() {
        use crate::downloader::resume::{save_resume_state, ResumeIdentity};
        use crate::downloader::segment::{FileRuntimeState, Segment};

        let body = b"healthy data from the same source".to_vec();
        let sha1 = sha1_smol::Sha1::from(body.as_slice()).digest().to_string();
        let (url, handle) = spawn_ranged_server(body.clone(), 3, true);
        let dest = unique_test_dest("damaged-resume");
        let part = crate::downloader::fs::partial_path(&dest);
        let resume = crate::downloader::fs::resume_path(&dest);
        let total = body.len() as u64;
        fs::write(&part, vec![0u8; total as usize]).unwrap();
        let state = Arc::new(FileRuntimeState::new(
            "damaged-resume".to_string(),
            total,
            vec![Arc::new(Segment::new(0, 0, 7, total - 1))],
        ));
        save_resume_state(
            &resume,
            &state,
            &ResumeIdentity {
                source_url: url.clone(),
                final_url: url.clone(),
                total,
                expected_sha1: Some(sha1.clone()),
                expected_sha512: None,
                etag: None,
                last_modified: None,
            },
        )
        .unwrap();

        let manager = DownloadManager::with_options(DownloadEngineOptions {
            max_connections_per_file: 1,
            candidate_retry_attempts: 0,
            ..DownloadEngineOptions::default()
        })
        .unwrap();
        let retried = Arc::new(AtomicBool::new(false));
        let seen = retried.clone();
        let result = manager
            .download_one(
                DownloadRequest::new("damaged-resume", vec![DownloadCandidate::new(url)], &dest)
                    .with_expected_sha1(sha1)
                    .with_expected_size(total),
                move |event| {
                    if matches!(event, DownloadEvent::CandidateRetrying { attempt: 0, .. }) {
                        seen.store(true, Ordering::Relaxed);
                    }
                },
            )
            .unwrap();
        assert!(result.ranged);
        assert!(retried.load(Ordering::Relaxed));
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!resume.exists());
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn 分片限流会进入来源冷却并切换备用源() {
        for status in [429, 503] {
            let body = b"archive from the backup source".to_vec();
            let server = Server::http("127.0.0.1:0").unwrap();
            let primary = format!("http://{}", server.server_addr());
            let probe_body = body.clone();
            let primary_handle = thread::spawn(move || {
                let probe = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                let range = range_header(&probe);
                respond_range_or_full(probe, &probe_body, range, false, false);
                let segment = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                segment
                    .respond(Response::empty(StatusCode(status)))
                    .unwrap();
            });
            let (backup, backup_handle) = spawn_ranged_server(body.clone(), 2, true);
            let dest = unique_test_dest("limited-range-source");
            let manager = DownloadManager::with_options(DownloadEngineOptions {
                max_connections_per_file: 1,
                candidate_retry_attempts: 0,
                ..DownloadEngineOptions::default()
            })
            .unwrap();
            let cooled = Arc::new(AtomicBool::new(false));
            let seen = cooled.clone();
            let limited = primary.clone();
            let result = manager
                .download_one(
                    DownloadRequest::new(
                        "limited-range",
                        vec![
                            DownloadCandidate::new(primary),
                            DownloadCandidate::new(backup.clone()),
                        ],
                        &dest,
                    )
                    .with_expected_size(body.len() as u64),
                    move |event| {
                        if let DownloadEvent::SourceCoolingDown { url, reason, .. } = event {
                            if url.starts_with(&limited)
                                && reason.contains(&format!("http status {status}"))
                            {
                                seen.store(true, Ordering::Relaxed);
                            }
                        }
                    },
                )
                .unwrap();
            assert!(result.url.starts_with(&backup));
            assert!(cooled.load(Ordering::Relaxed));
            assert_eq!(fs::read(&dest).unwrap(), body);
            let _ = fs::remove_file(dest);
            primary_handle.join().unwrap();
            backup_handle.join().unwrap();
        }
    }

    #[test]
    fn download_one_restarts_when_resume_cannot_continue() {
        let body = b"restart when resume is unavailable".to_vec();
        let (url, handle) = spawn_streaming_server(body.clone(), 2);
        let dest = unique_test_dest("restart-no-resume");
        let part = crate::downloader::fs::partial_path(&dest);
        fs::write(&part, b"old partial bytes").unwrap();
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "restart-no-resume-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let result = manager.download_one(request, |_| {}).unwrap();

        assert!(!result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!part.exists());
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn download_one_clears_failed_resume_before_fresh_streaming() {
        let body = b"failed resume must restart as a fresh stream".to_vec();
        let (url, handle) = spawn_failed_resume_then_streaming_server(body.clone());
        let dest = unique_test_dest("failed-resume-streaming");
        let part = crate::downloader::fs::partial_path(&dest);
        let resume = crate::downloader::fs::resume_path(&dest);
        fs::write(&part, b"old partial bytes").unwrap();
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "failed-resume-streaming-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let result = manager.download_one(request, |_| {}).unwrap();

        assert!(!result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!part.exists());
        assert!(!resume.exists());
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn download_one_keeps_resume_when_fresh_streaming_fails() {
        let body = b"failed streaming must keep the old resume".to_vec();
        let (url, handle) = spawn_failed_resume_then_status_server(body.clone(), 500);
        let dest = unique_test_dest("failed-streaming-keeps-resume");
        let part = crate::downloader::fs::partial_path(&dest);
        let stream = crate::downloader::fs::streaming_fallback_path(&dest);
        fs::write(&part, b"old partial bytes").unwrap();
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "failed-streaming-keeps-resume-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        assert!(manager.download_one(request, |_| {}).is_err());

        assert!(part.exists());
        assert!(fs::read(&part).unwrap().starts_with(b"old partial bytes"));
        assert!(!stream.exists());
        let _ = fs::remove_file(part);
        let _ = fs::remove_file(crate::downloader::fs::resume_path(&dest));
        handle.join().unwrap();
    }

    #[test]
    fn download_one_restarts_mixed_candidates_with_streaming_source() {
        let body = b"mixed candidates must retry the usable streaming source".to_vec();
        let (failed_url, failed_handle) = spawn_status_server(404, 1);
        let (streaming_url, streaming_handle) = spawn_streaming_server(body.clone(), 2);
        let dest = unique_test_dest("mixed-resume-candidates");
        let part = crate::downloader::fs::partial_path(&dest);
        let resume = crate::downloader::fs::resume_path(&dest);
        fs::write(&part, b"old partial bytes").unwrap();
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "mixed-resume-candidates-test",
            vec![
                DownloadCandidate::new(failed_url),
                DownloadCandidate::new(streaming_url),
            ],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let result = manager.download_one(request, |_| {}).unwrap();

        assert!(!result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!part.exists());
        assert!(!resume.exists());
        let _ = fs::remove_file(dest);
        failed_handle.join().unwrap();
        streaming_handle.join().unwrap();
    }

    #[test]
    fn 单项和批量下载保留另一个冷却来源的首次尝试() {
        for batch in [false, true] {
            let quick = Server::http("127.0.0.1:0").unwrap();
            let quick_url = format!("http://{}", quick.server_addr());
            let healthy = Server::http("127.0.0.1:0").unwrap();
            let healthy_url = format!("http://{}", healthy.server_addr());
            let quick_worker = thread::spawn(move || {
                for _ in 0..2 {
                    let req = quick.recv_timeout(Duration::from_secs(6)).unwrap().unwrap();
                    req.respond(Response::empty(StatusCode(429))).unwrap();
                }
            });
            let healthy_worker = thread::spawn(move || {
                for _ in 0..2 {
                    let req = healthy.recv_timeout(Duration::from_secs(6)).unwrap().unwrap();
                    req.respond(Response::from_data(b"cached after cooldown".to_vec())).unwrap();
                }
            });
            let manager = DownloadManager::with_options(DownloadEngineOptions {
                candidate_retry_attempts: 1,
                source_cooldown_duration: Duration::from_millis(15),
                ..DownloadEngineOptions::default()
            }).unwrap();
            manager.cooldowns.mark_url(&healthy_url, "先前请求限流", Duration::from_secs(1));
            let path = unique_test_dest("independent-retry");
            let request = DownloadRequest::new("two-sources",
                vec![DownloadCandidate::new(quick_url), DownloadCandidate::new(healthy_url)], &path);
            if batch {
                assert!(matches!(manager.download_many(vec![request], |_| {}).as_slice(), [DownloadOutcome::Finished(_)]));
            } else {
                manager.download_one(request, |_| {}).unwrap();
            }
            quick_worker.join().unwrap();
            healthy_worker.join().unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"cached after cooldown");
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn single_archive_attempt_returns_cooldown_to_its_caller() {
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let url = "https://deferred.invalid/archive.zip";
        manager.cooldowns.mark_url(
            url,
            "http status 503 Service Unavailable",
            Duration::from_secs(3),
        );
        let request = DownloadRequest::new(
            "deferred-archive-test",
            vec![DownloadCandidate::new(url)],
            unique_test_dest("deferred-archive"),
        );
        assert!(matches!(
            manager.download_one_with_source_wait(request, false, |_| {}),
            Err(DownloadOneError::Deferred(deferred)) if deferred.reason.contains("cooling down")
        ));
    }

    #[test]
    fn 超长冷却直接结束下载且保留服务器冷却() {
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let url = "https://waiting.example.invalid/library.bin";
        manager.cooldowns.mark_url(url, "Retry-After", Duration::from_secs(3600));
        let request = DownloadRequest::new(
            "long-wait", vec![DownloadCandidate::new(url)], unique_test_dest("long-wait"),
        );
        let single = manager.download_one(request.clone(), |_| {}).unwrap_err();
        assert!(single.contains("等待上限"), "{single}");
        let outcomes = manager.download_many(vec![request], |_| {});
        assert!(matches!(outcomes.as_slice(), [DownloadOutcome::Failed { error, .. }] if error.contains("等待上限")));
        assert!(manager.cooldowns.remaining_for_url(url).unwrap().remaining > Duration::from_secs(3500));
    }
    #[test]
    fn streaming_fallback_runs_before_unrelated_deferred_candidate() {
        let body = b"streaming fallback must not wait for another source".to_vec();
        let (streaming_url, streaming_handle) =
            spawn_failed_resume_then_streaming_server(body.clone());
        let deferred_url = "https://deferred.invalid/file.jar".to_string();
        let dest = unique_test_dest("streaming-before-deferred");
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        manager.cooldowns.mark_url(
            &deferred_url,
            "http status 503 Service Unavailable",
            Duration::from_secs(30),
        );
        let request = DownloadRequest::new(
            "streaming-before-deferred-test",
            vec![
                DownloadCandidate::new(streaming_url),
                DownloadCandidate::new(deferred_url),
            ],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let attempt = manager.run_file_attempt(
            request,
            0,
            1,
            Arc::new(|_| {}),
            Arc::new(AtomicBool::new(false)),
            true,
        );

        let FileTaskAttempt::Finished(result) = attempt else {
            panic!("流式兜底被无关的延迟候选阻断");
        };
        assert!(!result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), body);
        let _ = fs::remove_file(dest);
        streaming_handle.join().unwrap();
    }

    #[test]
    fn download_without_resume_falls_back_to_streaming_after_range_failure() {
        let body = b"without resume still needs streaming fallback".to_vec();
        let (url, handle) = spawn_failed_resume_then_streaming_server(body.clone());
        let dest = unique_test_dest("without-resume-fallback");
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "without-resume-fallback-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64)
        .without_resume();

        let result = manager.download_one(request, |_| {}).unwrap();

        assert!(!result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!crate::downloader::fs::partial_path(&dest).exists());
        assert!(!crate::downloader::fs::resume_path(&dest).exists());
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn ranged_failure_does_not_save_checkpoint_when_resume_is_disabled() {
        let body = b"disabled resume must not create metadata".to_vec();
        let (url, handle) = spawn_failed_resume_then_status_server(body.clone(), 404);
        let dest = unique_test_dest("disabled-resume-no-checkpoint");
        let part = crate::downloader::fs::partial_path(&dest);
        let resume = crate::downloader::fs::resume_path(&dest);
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "disabled-resume-no-checkpoint-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64)
        .without_resume();

        assert!(manager.download_one(request, |_| {}).is_err());

        assert!(!part.exists());
        assert!(!resume.exists());
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn cancelled_ranged_download_cleans_artifacts_when_resume_is_disabled() {
        let body = vec![7_u8; 64 * 1024];
        let (url, segment_started, handle) = spawn_delayed_ranged_server(body.clone());
        let dest = unique_test_dest("cancelled-without-resume");
        let part = crate::downloader::fs::partial_path(&dest);
        let resume = crate::downloader::fs::resume_path(&dest);
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.manager_tick = Duration::from_millis(5);
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let worker_manager = manager.clone();
        let request = DownloadRequest::new(
            "cancelled-without-resume-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64)
        .without_resume();
        let worker = thread::spawn(move || worker_manager.download_one(request, |_| {}));

        segment_started
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        manager.cancel_all();
        let error = worker.join().unwrap().unwrap_err();

        assert!(error.contains("cancel"));
        assert!(!part.exists());
        assert!(!resume.exists());
        assert!(!dest.exists());
        handle.join().unwrap();
    }

    #[test]
    fn cancelled_ranged_download_keeps_artifacts_when_resume_is_enabled() {
        let body = vec![9_u8; 64 * 1024];
        let (url, segment_started, handle) = spawn_delayed_ranged_server(body.clone());
        let dest = unique_test_dest("cancelled-with-resume");
        let part = crate::downloader::fs::partial_path(&dest);
        let resume = crate::downloader::fs::resume_path(&dest);
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.manager_tick = Duration::from_millis(5);
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let worker_manager = manager.clone();
        let request = DownloadRequest::new(
            "cancelled-with-resume-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);
        let worker = thread::spawn(move || worker_manager.download_one(request, |_| {}));

        segment_started
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        manager.cancel_all();
        let error = worker.join().unwrap().unwrap_err();

        assert!(error.contains("cancel"));
        assert!(part.exists());
        assert!(resume.exists());
        assert!(!dest.exists());
        let _ = fs::remove_file(part);
        let _ = fs::remove_file(resume);
        handle.join().unwrap();
    }

    #[test]
    fn 带可信摘要的下载可以复用从备份恢复的文件() {
        let body = b"old destination restored before candidate dispatch".to_vec();
        let dest = unique_test_dest("recover-replacement-at-start");
        let backup = crate::downloader::fs::replacement_backup_path(&dest);
        fs::write(&backup, &body).unwrap();
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let request = DownloadRequest::new(
            "recover-replacement-at-start-test",
            vec![DownloadCandidate::new("http://127.0.0.1:1/unreachable")],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64)
        .with_expected_sha1(sha1_smol::Sha1::from(&body).digest().to_string());

        let result = manager.download_one(request, |_| {}).unwrap();

        assert!(result.url.is_empty());
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!backup.exists());
        let _ = fs::remove_file(dest);
    }

    #[test]
    fn 无摘要的备份跨两次下载校验且仅在成功时清理() {
        let previous = b"old";
        let downloaded = b"new";
        let dest = unique_test_dest("keep-unconfirmed-backup");
        let backup = crate::downloader::fs::replacement_backup_path(&dest);
        fs::write(&backup, previous).unwrap();
        let mut options = DownloadEngineOptions::default();
        options.max_connections_per_file = 1;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();

        let (bad_url, bad_requests, bad_server) =
            spawn_optional_streaming_server(b"invalid".to_vec());
        let request = |url| {
            DownloadRequest::new(
                "keep-unconfirmed-backup",
                vec![DownloadCandidate::new(url)],
                dest.clone(),
            )
            .with_expected_size(downloaded.len() as u64)
        };
        assert!(manager.download_one(request(bad_url), |_| {}).is_err());
        bad_server.join().unwrap();
        assert!(bad_requests.load(Ordering::Relaxed) > 0);
        assert!(!dest.exists());
        assert_eq!(fs::read(&backup).unwrap(), previous);

        let (url, requests, server) = spawn_optional_streaming_server(downloaded.to_vec());
        let result = manager.download_one(request(url), |_| {}).unwrap();
        server.join().unwrap();
        assert!(requests.load(Ordering::Relaxed) > 0);
        assert!(!result.url.is_empty());
        assert_eq!(fs::read(&dest).unwrap(), downloaded);
        assert!(!backup.exists());
        fs::remove_file(dest).unwrap();
    }

    #[test]
    fn streaming_pressure_after_range_failure_is_deferred() {
        let body = b"stream pressure should defer".to_vec();
        let (url, handle) = spawn_failed_resume_then_status_server(body.clone(), 429);
        let dest = unique_test_dest("stream-pressure-deferred");
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        options.source_cooldown_duration = Duration::from_millis(10);
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "stream-pressure-deferred-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(body.len() as u64);

        let attempt = manager.run_file_attempt(
            request,
            0,
            1,
            Arc::new(|_| {}),
            Arc::new(AtomicBool::new(false)),
            true,
        );

        assert!(matches!(attempt, FileTaskAttempt::Deferred { .. }));
        let _ = fs::remove_file(crate::downloader::fs::partial_path(&dest));
        let _ = fs::remove_file(crate::downloader::fs::resume_path(&dest));
        handle.join().unwrap();
    }

    #[test]
    fn changed_range_identity_falls_back_without_mixing_parts() {
        let old_body = b"old range identity body".to_vec();
        let new_body = b"new range identity body".to_vec();
        assert_eq!(old_body.len(), new_body.len());
        let (url, if_range_rx, handle) =
            spawn_changed_identity_then_streaming_server(old_body, new_body.clone());
        let dest = unique_test_dest("changed-range-identity");
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_connections_per_file = 1;
        options.segment_retries = 0;
        options.candidate_retry_attempts = 0;
        let manager = DownloadManager::with_options(options).unwrap();
        let request = DownloadRequest::new(
            "changed-range-identity-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(new_body.len() as u64);

        let result = manager.download_one(request, |_| {}).unwrap();

        assert_eq!(
            if_range_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "\"v1\""
        );
        assert!(!result.ranged);
        assert_eq!(fs::read(&dest).unwrap(), new_body);
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn download_one_keeps_resume_when_probe_status_fails() {
        let (url, handle) = spawn_status_server(404, 1);
        let dest = unique_test_dest("resume-http-status");
        let part = crate::downloader::fs::partial_path(&dest);
        fs::write(&part, b"old partial bytes").unwrap();
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let request = DownloadRequest::new(
            "resume-http-status-test",
            vec![DownloadCandidate::new(url)],
            dest.clone(),
        )
        .with_expected_size(100);

        let error = manager.download_one(request, |_| {}).unwrap_err();

        assert!(error.contains("http status 404"));
        assert!(part.exists());
        let _ = fs::remove_file(part);
        let _ = fs::remove_file(dest);
        handle.join().unwrap();
    }

    #[test]
    fn 已有断点且只拒绝范围请求时可以整流下载() {
        for range_status in [400, 403] {
            verify_rejected_range_fallback(range_status, 200);
        }
    }

    #[test]
    fn 普通下载也被拒绝时保留原断点() {
        verify_rejected_range_fallback(403, 403);
    }

    fn verify_rejected_range_fallback(range_status: u16, whole_status: u16) {
        let body = b"full-response-fixture";
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let dest = unique_test_dest("range-rejected-resume");
        let part = crate::downloader::fs::partial_path(&dest);
        let resume = crate::downloader::fs::resume_path(&dest);
        fs::write(&part, b"original partial").unwrap();
        fs::write(&resume, b"original checkpoint").unwrap();
        let keep_part = part.clone();
        let keep_resume = resume.clone();
        let worker = thread::spawn(move || {
            let probe = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            assert!(range_header(&probe).is_some());
            probe.respond(Response::empty(StatusCode(range_status))).unwrap();
            let full = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            assert!(range_header(&full).is_none());
            assert_eq!(fs::read(keep_part).unwrap(), b"original partial");
            assert_eq!(fs::read(keep_resume).unwrap(), b"original checkpoint");
            if whole_status == 200 {
                full.respond(Response::from_data(body.to_vec())).unwrap();
            } else {
                full.respond(Response::empty(StatusCode(whole_status))).unwrap();
            }
        });
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let request =
            DownloadRequest::new("range-rejected", vec![DownloadCandidate::new(url)], &dest)
                .with_expected_size(body.len() as u64);

        let result = manager.download_one(request, |_| {});
        worker.join().unwrap();
        if whole_status == 200 {
            assert!(!result.unwrap().ranged);
            assert_eq!(fs::read(&dest).unwrap().as_slice(), body.as_slice());
            assert!(!part.exists());
            assert!(!resume.exists());
            fs::remove_file(dest).unwrap();
        } else {
            assert!(result.unwrap_err().contains("http status 403"));
            assert!(!dest.exists());
            assert_eq!(fs::read(&part).unwrap(), b"original partial");
            assert_eq!(fs::read(&resume).unwrap(), b"original checkpoint");
            fs::remove_file(part).unwrap();
            fs::remove_file(resume).unwrap();
        }
    }

    #[test]
    fn 整流回退重新从入口取得本次请求的地址() {
        let body = b"full document";
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/entry", server.server_addr());
        let worker = thread::spawn(move || {
            for (path, is_range) in [
                ("/entry", true),
                ("/range", true),
                ("/entry", false),
                ("/whole", false),
            ] {
                let incoming = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                assert_eq!(incoming.url(), path);
                assert_eq!(range_header(&incoming).is_some(), is_range);
                let response = match path {
                    "/entry" => Response::empty(StatusCode(302))
                        .with_data(std::io::Cursor::new(Vec::new()), Some(0))
                        .with_header(header(
                            "Location",
                            if is_range { "/range" } else { "/whole" },
                        )),
                    "/range" => Response::from_data(Vec::new()).with_status_code(400),
                    _ => Response::from_data(body.to_vec()),
                };
                incoming.respond(response).unwrap();
            }
        });
        let dest = unique_test_dest("range-redirect");
        fs::write(crate::downloader::fs::partial_path(&dest), b"old bytes").unwrap();
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let request =
            DownloadRequest::new("range-redirect", vec![DownloadCandidate::new(url)], &dest)
                .with_expected_size(body.len() as u64);
        let result = manager.download_one(request, |_| {}).unwrap();
        assert!(result.url.ends_with("/whole"));
        assert_eq!(fs::read(&dest).unwrap(), body);
        worker.join().unwrap();
        fs::remove_file(dest).unwrap();
    }

    #[test]
    fn 探测收到429立即交给调度器() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", server.server_addr());
        let worker = thread::spawn(move || {
            let probe = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            assert!(range_header(&probe).is_some());
            probe
                .respond(Response::empty(StatusCode(429)).with_header(header("Retry-After", "90")))
                .unwrap();
            assert!(server
                .recv_timeout(Duration::from_millis(300))
                .unwrap()
                .is_none());
        });
        let dest = unique_test_dest("probe-throttled");
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let request =
            DownloadRequest::new("probe-throttled", vec![DownloadCandidate::new(&url)], &dest);
        let result = manager.download_one_with_source_wait(request, false, |_| {});
        assert!(matches!(result, Err(DownloadOneError::Deferred(_))));
        assert!(
            manager.cooldowns.remaining_for_url(&url).unwrap().remaining > Duration::from_secs(80)
        );
        assert!(!dest.exists());
        worker.join().unwrap();
    }

    #[test]
    fn 分片限流按实际响应来源冷却() {
        let entry = Server::http("127.0.0.1:0").unwrap();
        let cdn = Server::http("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", entry.server_addr());
        let url = format!("{origin}/file");
        let cdn_url = format!("http://{}/file", cdn.server_addr());
        let location = cdn_url.clone();
        let worker = thread::spawn(move || {
            let probe = entry.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
            assert_eq!(range_header(&probe).as_deref(), Some("bytes=0-0"));
            probe
                .respond(
                    Response::from_data(vec![1])
                        .with_status_code(StatusCode(206))
                        .with_header(header("Content-Range", "bytes 0-0/4"))
                        .with_header(header("ETag", "\"stable\"")),
                )
                .unwrap();

            let segment = entry.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
            assert_eq!(range_header(&segment).as_deref(), Some("bytes=0-3"));
            segment
                .respond(
                    Response::empty(StatusCode(302)).with_header(header("Location", &location)),
                )
                .unwrap();
            let redirected = cdn.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
            assert_eq!(range_header(&redirected).as_deref(), Some("bytes=0-3"));
            redirected
                .respond(Response::empty(StatusCode(503)).with_header(header("Retry-After", "90")))
                .unwrap();
        });

        let dest = unique_test_dest("segment-throttle-redirect");
        let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let request = DownloadRequest::new(
            "segment-throttle-redirect",
            vec![DownloadCandidate::new(url)],
            &dest,
        )
        .with_expected_size(4)
        .without_resume();
        assert!(matches!(
            manager.download_one_with_source_wait(request, false, |_| {}),
            Err(DownloadOneError::Deferred(_))
        ));
        worker.join().unwrap();
        assert!(
            manager
                .cooldowns
                .remaining_for_url(&cdn_url)
                .unwrap()
                .remaining
                > Duration::from_secs(80)
        );
        assert!(manager
            .cooldowns
            .remaining_for_url(&format!("{origin}/other"))
            .is_none());
        assert!(!dest.exists());
    }

    #[test]
    fn 全量回退按实际响应而非探测长度校验() {
        let body = b"whole file";
        for (ranged_probe, expected_size) in [(false, None), (false, Some(10)), (true, Some(10))] {
            let server = Server::http("127.0.0.1:0").unwrap();
            let url = format!("http://{}/file", server.server_addr());
            let worker = thread::spawn(move || {
                let probe = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                assert_eq!(range_header(&probe).as_deref(), Some("bytes=0-0"));
                let mut response = Response::from_data(vec![1]);
                if ranged_probe {
                    response = response
                        .with_status_code(StatusCode(206))
                        .with_header(header("Content-Range", "bytes 0-0/1"))
                        .with_header(header("ETag", "\"range-representation\""));
                }
                probe.respond(response).unwrap();
                let whole = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                assert!(range_header(&whole).is_none());
                whole.respond(Response::from_data(body.to_vec())).unwrap();
            });

            let dest = unique_test_dest("probe-unrelated-size");
            let manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
            let mut request = DownloadRequest::new(
                "probe-unrelated-size",
                vec![DownloadCandidate::new(url)],
                &dest,
            );
            request.expected_size = expected_size;
            let result = manager.download_one(request, |_| {}).unwrap();
            worker.join().unwrap();
            assert!(!result.ranged);
            assert_eq!(fs::read(&dest).unwrap(), body);
            fs::remove_file(dest).unwrap();
        }
    }

    #[test]
    fn download_many_finishes_with_global_connection_limit() {
        let body_a = b"first batch body".to_vec();
        let body_b = b"second batch body".to_vec();
        let (url_a, handle_a) = spawn_streaming_server(body_a.clone(), 2);
        let (url_b, handle_b) = spawn_streaming_server(body_b.clone(), 2);
        let dest_a = unique_test_dest("many-a");
        let dest_b = unique_test_dest("many-b");
        let mut options = DownloadEngineOptions::default();
        options.max_global_connections = 1;
        options.max_active_files = 2;
        let manager = DownloadManager::with_options(options).unwrap();
        let requests = vec![
            DownloadRequest::new(
                "many-a",
                vec![DownloadCandidate::new(url_a)],
                dest_a.clone(),
            )
            .with_expected_size(body_a.len() as u64),
            DownloadRequest::new(
                "many-b",
                vec![DownloadCandidate::new(url_b)],
                dest_b.clone(),
            )
            .with_expected_size(body_b.len() as u64),
        ];

        let outcomes = manager.download_many(requests, |_| {});

        assert_eq!(outcomes.len(), 2);
        assert!(matches!(outcomes[0], DownloadOutcome::Finished(_)));
        assert!(matches!(outcomes[1], DownloadOutcome::Finished(_)));
        assert_eq!(fs::read(&dest_a).unwrap(), body_a);
        assert_eq!(fs::read(&dest_b).unwrap(), body_b);
        let _ = fs::remove_file(dest_a);
        let _ = fs::remove_file(dest_b);
        handle_a.join().unwrap();
        handle_b.join().unwrap();
    }

    fn spawn_ranged_server(
        body: Vec<u8>,
        requests: usize,
        validator: bool,
    ) -> (String, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let handle = thread::spawn(move || {
            for _ in 0..requests {
                let request = server.recv().unwrap();
                let range = range_header(&request);
                if let Some((start, end)) = range.and_then(|range| parse_range(&range, body.len()))
                {
                    let chunk = body[start..=end].to_vec();
                    let response = Response::from_data(chunk)
                        .with_status_code(StatusCode(206))
                        .with_header(header(
                            "Content-Range",
                            &format!("bytes {start}-{end}/{}", body.len()),
                        ))
                        .with_header(header("Accept-Ranges", "bytes"));
                    let response = if validator {
                        response.with_header(header("ETag", "\"test-file\""))
                    } else {
                        assert_eq!(range_header(&request).as_deref(), Some("bytes=0-0"));
                        response
                    };
                    request.respond(response).unwrap();
                } else {
                    request
                        .respond(
                            Response::from_data(body.clone())
                                .with_header(header("Content-Length", &body.len().to_string())),
                        )
                        .unwrap();
                }
            }
        });
        (url, handle)
    }

    fn spawn_wrong_content_range_server(body: Vec<u8>) -> (String, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let handle = thread::spawn(move || {
            for request_index in 0..2 {
                let request = server.recv().unwrap();
                let range = range_header(&request);
                if request_index == 0 {
                    if let Some((start, end)) =
                        range.and_then(|range| parse_range(&range, body.len()))
                    {
                        let chunk = body[start..=end].to_vec();
                        request
                            .respond(
                                Response::from_data(chunk)
                                    .with_status_code(StatusCode(206))
                                    .with_header(header(
                                        "Content-Range",
                                        &format!("bytes {start}-{end}/{}", body.len()),
                                    ))
                                    .with_header(header("Accept-Ranges", "bytes"))
                                    .with_header(header("ETag", "\"test-file\"")),
                            )
                            .unwrap();
                    } else {
                        request.respond(Response::empty(StatusCode(400))).unwrap();
                    }
                } else {
                    request
                        .respond(
                            Response::from_data(body.clone())
                                .with_status_code(StatusCode(206))
                                .with_header(header(
                                    "Content-Range",
                                    &format!("bytes 1-{}/{}", body.len(), body.len() + 1),
                                ))
                                .with_header(header("Accept-Ranges", "bytes"))
                                .with_header(header("ETag", "\"test-file\"")),
                        )
                        .unwrap();
                }
            }
        });
        (url, handle)
    }

    fn spawn_short_content_range_server(body: Vec<u8>) -> (String, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let handle = thread::spawn(move || {
            for request_index in 0..2 {
                let request = server.recv().unwrap();
                let range = range_header(&request);
                if request_index == 0 {
                    if let Some((start, end)) =
                        range.and_then(|range| parse_range(&range, body.len()))
                    {
                        let chunk = body[start..=end].to_vec();
                        request
                            .respond(
                                Response::from_data(chunk)
                                    .with_status_code(StatusCode(206))
                                    .with_header(header(
                                        "Content-Range",
                                        &format!("bytes {start}-{end}/{}", body.len()),
                                    ))
                                    .with_header(header("Accept-Ranges", "bytes"))
                                    .with_header(header("ETag", "\"test-file\"")),
                            )
                            .unwrap();
                    } else {
                        request.respond(Response::empty(StatusCode(400))).unwrap();
                    }
                } else {
                    request
                        .respond(
                            Response::from_data(body.clone())
                                .with_status_code(StatusCode(206))
                                .with_header(header(
                                    "Content-Range",
                                    &format!("bytes 0-{}/{}", body.len() / 2, body.len()),
                                ))
                                .with_header(header("Accept-Ranges", "bytes"))
                                .with_header(header("ETag", "\"test-file\"")),
                        )
                        .unwrap();
                }
            }
        });
        (url, handle)
    }

    fn spawn_abort_preserves_error_server(body: Vec<u8>) -> (String, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            for request_index in 0..3 {
                let request = server.recv().unwrap();
                let body = body.clone();
                workers.push(thread::spawn(move || {
                    let range = range_header(&request);
                    if request_index == 0 {
                        respond_range_or_full(request, &body, range, false, false);
                        return;
                    }

                    let Some((start, _)) = range
                        .as_deref()
                        .and_then(|range| parse_range(range, body.len()))
                    else {
                        respond_range_or_full(request, &body, range, false, false);
                        return;
                    };

                    if start == 0 {
                        thread::sleep(Duration::from_millis(500));
                        respond_range_or_full(request, &body, range, false, false);
                    } else {
                        respond_range_or_full(request, &body, range, true, false);
                    }
                }));
            }

            for worker in workers {
                let _ = worker.join();
            }
        });
        (url, handle)
    }

    fn spawn_streaming_server(body: Vec<u8>, requests: usize) -> (String, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let handle = thread::spawn(move || {
            for _ in 0..requests {
                let request = server.recv().unwrap();
                request
                    .respond(
                        Response::from_data(body.clone())
                            .with_header(header("Content-Length", &body.len().to_string())),
                    )
                    .unwrap();
            }
        });
        (url, handle)
    }

    fn spawn_optional_streaming_server(
        body: Vec<u8>,
    ) -> (String, Arc<AtomicUsize>, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let handle = thread::spawn(move || {
            while let Some(request) = server.recv_timeout(Duration::from_millis(500)).unwrap() {
                request_count.fetch_add(1, Ordering::Relaxed);
                let _ = request.respond(
                    Response::from_data(body.clone())
                        .with_header(header("Content-Length", &body.len().to_string())),
                );
                if request_count.load(Ordering::Relaxed) >= 2 {
                    break;
                }
            }
        });
        (url, requests, handle)
    }

    fn spawn_delayed_ranged_server(
        body: Vec<u8>,
    ) -> (String, mpsc::Receiver<()>, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let (started_tx, started_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            for request_index in 0..2 {
                let request = server.recv().unwrap();
                let range = range_header(&request);
                if request_index == 1 {
                    started_tx.send(()).unwrap();
                    thread::sleep(Duration::from_millis(300));
                }
                respond_range_or_full(request, &body, range, false, false);
            }
        });
        (url, started_rx, handle)
    }

    fn spawn_failed_resume_then_streaming_server(
        body: Vec<u8>,
    ) -> (String, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let handle = thread::spawn(move || {
            for request_index in 0..3 {
                let request = server.recv().unwrap();
                let range = range_header(&request);
                match request_index {
                    0 => respond_range_or_full(request, &body, range, false, false),
                    1 => respond_range_or_full(request, &body, range, true, false),
                    _ => {
                        request
                            .respond(
                                Response::from_data(body.clone())
                                    .with_header(header("Content-Length", &body.len().to_string())),
                            )
                            .unwrap();
                    }
                }
            }
        });
        (url, handle)
    }

    fn spawn_failed_resume_then_status_server(
        body: Vec<u8>,
        status: u16,
    ) -> (String, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let handle = thread::spawn(move || {
            for request_index in 0..3 {
                let request = server.recv().unwrap();
                let range = range_header(&request);
                match request_index {
                    0 => respond_range_or_full(request, &body, range, false, false),
                    1 => respond_range_or_full(request, &body, range, true, false),
                    _ => request
                        .respond(Response::empty(StatusCode(status)))
                        .unwrap(),
                }
            }
        });
        (url, handle)
    }

    fn spawn_changed_identity_then_streaming_server(
        old_body: Vec<u8>,
        new_body: Vec<u8>,
    ) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            for request_index in 0..3 {
                let request = server.recv().unwrap();
                if request_index == 2 {
                    request
                        .respond(
                            Response::from_data(new_body.clone())
                                .with_header(header("Content-Length", &new_body.len().to_string())),
                        )
                        .unwrap();
                    continue;
                }

                if request_index == 1 {
                    tx.send(header_value(&request, "If-Range").unwrap_or_default())
                        .unwrap();
                }
                let body = if request_index == 0 {
                    &old_body
                } else {
                    &new_body
                };
                let range = range_header(&request)
                    .and_then(|range| parse_range(&range, body.len()))
                    .unwrap();
                let etag = if request_index == 0 {
                    "\"v1\""
                } else {
                    "\"v2\""
                };
                request
                    .respond(
                        Response::from_data(body[range.0..=range.1].to_vec())
                            .with_status_code(StatusCode(206))
                            .with_header(header(
                                "Content-Range",
                                &format!("bytes {}-{}/{}", range.0, range.1, body.len()),
                            ))
                            .with_header(header("Accept-Ranges", "bytes"))
                            .with_header(header("ETag", etag)),
                    )
                    .unwrap();
            }
        });
        (url, rx, handle)
    }

    fn spawn_status_server(status: u16, requests: usize) -> (String, thread::JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let handle = thread::spawn(move || {
            for _ in 0..requests {
                let request = server.recv().unwrap();
                request
                    .respond(Response::empty(StatusCode(status)))
                    .unwrap();
            }
        });
        (url, handle)
    }

    fn range_header(request: &tiny_http::Request) -> Option<String> {
        header_value(request, "Range")
    }

    fn header_value(request: &tiny_http::Request, name: &'static str) -> Option<String> {
        request
            .headers()
            .iter()
            .find(|header| header.field.equiv(name))
            .map(|header| header.value.as_str().to_string())
    }

    fn parse_range(value: &str, len: usize) -> Option<(usize, usize)> {
        let range = value.strip_prefix("bytes=")?;
        let (start, end) = range.split_once('-')?;
        let start = start.parse::<usize>().ok()?;
        let end = if end.is_empty() {
            len.saturating_sub(1)
        } else {
            end.parse::<usize>().ok()?.min(len.saturating_sub(1))
        };
        if start <= end && end < len {
            Some((start, end))
        } else {
            None
        }
    }

    fn respond_range_or_full(
        request: tiny_http::Request,
        body: &[u8],
        range: Option<String>,
        shift_start: bool,
        short_end: bool,
    ) {
        if let Some((start, end)) = range.and_then(|range| parse_range(&range, body.len())) {
            let chunk = body[start..=end].to_vec();
            let header_start = if shift_start { start + 1 } else { start };
            let header_end = if short_end {
                start + (end - start) / 2
            } else {
                end
            };
            let _ = request.respond(
                Response::from_data(chunk)
                    .with_status_code(StatusCode(206))
                    .with_header(header(
                        "Content-Range",
                        &format!("bytes {header_start}-{header_end}/{}", body.len()),
                    ))
                    .with_header(header("Accept-Ranges", "bytes"))
                    .with_header(header("ETag", "\"test-file\"")),
            );
        } else {
            let _ = request.respond(
                Response::from_data(body.to_vec())
                    .with_header(header("Content-Length", &body.len().to_string())),
            );
        }
    }

    fn header(name: &str, value: &str) -> Header {
        Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
    }

    fn unique_test_dest(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("oaoi-{label}-download-test-{nonce}.bin"))
    }
}

fn next_ready_request(
    queue: &Arc<Mutex<VecDeque<QueuedRequest>>>,
    cancel: &AtomicBool,
) -> Option<QueuedRequest> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }

        let wait = {
            let mut queue = queue.lock().unwrap();
            if queue.is_empty() {
                return None;
            }

            let now = Instant::now();
            if let Some(index) = queue.iter().position(|item| item.available_at <= now) {
                return queue.remove(index);
            }

            queue
                .iter()
                .map(|item| item.available_at.saturating_duration_since(now))
                .min()
                .unwrap_or_else(|| Duration::from_millis(250))
        };

        thread::sleep(wait.min(Duration::from_millis(250)));
    }
}

pub(crate) fn source_wait_budget_error(reason: &str) -> String {
    format!(
        "下载来源暂不可用，已超出本次 {} 秒的等待上限，请稍后重试：{reason}",
        MAX_SOURCE_WAIT_PER_TASK.as_secs()
    )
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
