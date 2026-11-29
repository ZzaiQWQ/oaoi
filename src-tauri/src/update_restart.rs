//! 普通权限更新的重启代理和进程状态校验。

use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::ffi::{c_void, OsStr};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(100);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone)]
struct Protocol {
    directory: PathBuf,
    nonce: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
enum Message {
    Online,
    Watch { handle: u64 },
    Heartbeat { pid: u32, sequence: u64 },
    ParentExited,
    Ready,
    Start,
    Healthy,
    Stopped { reason: String },
    Unsafe { reason: String },
    Stop,
    Commit,
    Restart,
    Done,
    Cancel,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    nonce: String,
    message: Message,
}

impl Protocol {
    fn new(new_exe: &Path, nonce: &str) -> Result<Self, String> {
        if nonce.len() != 32 || !nonce.bytes().all(|ch| ch.is_ascii_hexdigit()) {
            return Err("更新重启代理的会话令牌无效".to_string());
        }
        if new_exe.file_name() != Some(OsStr::new("oaoi.new.exe")) {
            return Err("更新重启代理的新版本路径无效".to_string());
        }
        let directory = new_exe
            .parent()
            .filter(|parent| parent.is_absolute())
            .ok_or_else(|| "更新重启代理的会话目录无效".to_string())?
            .to_path_buf();
        Ok(Self {
            directory,
            nonce: nonce.to_string(),
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory
            .join(format!("restart-{}-{}.json", self.nonce, name))
    }

    fn write(&self, name: &str, message: Message) -> Result<(), String> {
        self.write_message(name, message, false)
    }

    fn write_message(&self, name: &str, message: Message, replace: bool) -> Result<(), String> {
        let path = self.path(name);
        let temporary = path.with_extension("writing");
        let content = serde_json::to_vec(&Envelope {
            nonce: self.nonce.clone(),
            message,
        })
        .map_err(|error| error.to_string())?;
        // 先落盘再改名，命令只发布一次，心跳原子替换。
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| format!("创建更新代理消息失败: {}", error))?;
        file.write_all(&content)
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("写入更新代理消息失败: {}", error))?;
        drop(file);
        if replace {
            // 心跳文件名包含会话令牌，更新器路径未超限时消息路径也可能超过 MAX_PATH。
            let source = crate::windows_paths::extended_path_wide(&temporary)
                .map_err(|error| format!("解析更新代理临时消息路径失败: {}", error))?;
            let target = crate::windows_paths::extended_path_wide(&path)
                .map_err(|error| format!("解析更新代理心跳路径失败: {}", error))?;
            if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), 0x1 | 0x8) } == 0 {
                return Err(format!(
                    "刷新更新代理心跳失败: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        } else {
            std::fs::rename(&temporary, &path)
                .map_err(|error| format!("发布更新代理消息失败: {}", error))
        }
    }

    fn read(&self, name: &str) -> Result<Option<Message>, String> {
        let path = self.path(name);
        let data = match std::fs::read(&path) {
            Ok(data) if data.len() <= 16 * 1024 => data,
            Ok(_) => return Err("更新代理消息过大".to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("读取更新代理消息失败: {}", error)),
        };
        let envelope: Envelope = serde_json::from_slice(&data)
            .map_err(|error| format!("更新代理消息格式无效: {}", error))?;
        if envelope.nonce != self.nonce {
            return Err("更新代理消息不属于当前会话".to_string());
        }
        Ok(Some(envelope.message))
    }

    fn wait(
        &self,
        name: &str,
        timeout: Duration,
        check_peer: impl Fn() -> Result<(), String>,
    ) -> Result<Message, String> {
        let start = Instant::now();
        loop {
            if let Some(message) = self.read(name)? {
                return Ok(message);
            }
            check_peer()?;
            if self.read("cancel")?.is_some() {
                return Err("更新重启代理已取消".to_string());
            }
            if start.elapsed() >= timeout {
                return Err(format!("等待更新代理消息 {} 超时", name));
            }
            std::thread::sleep(POLL);
        }
    }
}

struct ProcessHandle(*mut c_void);

impl ProcessHandle {
    fn open(pid: u32) -> Result<Self, String> {
        let handle = unsafe { OpenProcess(0x00100000, 0, pid) };
        if handle.is_null() {
            Err(format!(
                "无法监测更新进程: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(Self(handle))
        }
    }

    fn ensure_running(&self) -> Result<(), String> {
        if self.has_exited()? {
            Err("更新协作进程已退出".to_string())
        } else {
            Ok(())
        }
    }

    fn has_exited(&self) -> Result<bool, String> {
        match unsafe { WaitForSingleObject(self.0, 0) } {
            0x102 => Ok(false),
            0 => Ok(true),
            _ => Err(format!(
                "检查更新协作进程失败: {}",
                std::io::Error::last_os_error()
            )),
        }
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub fn ensure_unprivileged_update() -> Result<(), String> {
    let mut token = std::ptr::null_mut();
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION: u32 = 20;
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(format!(
            "无法确认当前更新权限: {}",
            std::io::Error::last_os_error()
        ));
    }
    let token = ProcessHandle(token);
    let mut elevated = 0u32;
    let mut size = 0u32;
    let status = unsafe {
        GetTokenInformation(
            token.0,
            TOKEN_ELEVATION,
            (&mut elevated as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
            &mut size,
        )
    };
    if status == 0 || size != std::mem::size_of::<u32>() as u32 {
        return Err("无法确认当前更新权限，请手动更新".to_string());
    }
    if elevated != 0 {
        return Err("管理员权限下无法安全启动便携更新助手，请使用官方发行包手动更新".to_string());
    }
    Ok(())
}

pub struct RestartClient {
    protocol: Protocol,
    broker_pid: u32,
    last_sequence: Cell<u64>,
    last_heartbeat: Cell<Instant>,
}

pub struct StartFailure {
    pub message: String,
    pub safe_to_restore: bool,
}

impl RestartClient {
    pub fn from_args(args: &[String]) -> Result<Option<Self>, String> {
        if args.len() == 5 {
            return Ok(None);
        }
        if args.len() != 8 || args.get(5).map(String::as_str) != Some("--restart-broker") {
            return Err("更新重启代理参数无效".to_string());
        }
        let pid = args[7]
            .parse::<u32>()
            .map_err(|_| "更新重启代理进程无效".to_string())?;
        let client = Self {
            protocol: Protocol::new(Path::new(&args[3]), &args[6])?,
            broker_pid: pid,
            last_sequence: Cell::new(0),
            last_heartbeat: Cell::new(Instant::now()),
        };
        expect(
            client
                .protocol
                .wait("ready", HANDSHAKE_TIMEOUT, || client.ensure_active())?,
            Message::Ready,
        )?;
        client.protocol.write("helper-ready", Message::Ready)?;
        Ok(Some(client))
    }

    pub fn ensure_active(&self) -> Result<(), String> {
        if self.protocol.read("cancel")?.is_some() {
            return Err("更新已取消".to_string());
        }
        // 心跳的进程 ID 匹配且序号递增时，刷新原用户重启代理的存活计时。
        match self.protocol.read("heartbeat")? {
            Some(Message::Heartbeat { pid, sequence })
                if pid == self.broker_pid && sequence > 0 =>
            {
                if sequence > self.last_sequence.get() {
                    self.last_sequence.set(sequence);
                    self.last_heartbeat.set(Instant::now());
                }
                if self.last_heartbeat.get().elapsed() >= Duration::from_secs(10) {
                    return Err("原用户重启代理已停止响应".to_string());
                }
            }
            _ => return Err("原用户重启代理心跳无效".to_string()),
        }
        Ok(())
    }

    pub fn wait_for_parent_exit(&self) -> Result<(), String> {
        expect(
            self.protocol
                .wait("parent-exited", Duration::from_secs(120), || {
                    self.ensure_active()
                })?,
            Message::ParentExited,
        )
    }

    pub fn start_new(&self) -> Result<(), StartFailure> {
        let result = (|| {
            self.ensure_active()?;
            self.protocol.write("start", Message::Start)?;
            self.protocol
                .wait("health", Duration::from_secs(135), || self.ensure_active())
        })();
        match result {
            Ok(Message::Healthy) => Ok(()),
            Ok(Message::Stopped { reason }) => Err(StartFailure {
                message: reason,
                safe_to_restore: true,
            }),
            Ok(Message::Unsafe { reason }) => Err(StartFailure {
                message: reason,
                safe_to_restore: false,
            }),
            other => {
                let reason = other
                    .err()
                    .unwrap_or_else(|| "更新代理健康响应无效".to_string());
                match self.stop_new() {
                    Ok(()) => Err(StartFailure {
                        message: reason,
                        safe_to_restore: true,
                    }),
                    Err(stop_error) => Err(StartFailure {
                        message: format!("{}；{}", reason, stop_error),
                        safe_to_restore: false,
                    }),
                }
            }
        }
    }

    pub fn stop_new(&self) -> Result<(), String> {
        self.protocol.write("stop", Message::Stop)?;
        match self
            .protocol
            .wait("stopped", Duration::from_secs(20), || self.ensure_active())?
        {
            Message::Stopped { .. } => Ok(()),
            _ => Err("未能确认新版本已停止，保留备份以免覆盖运行中的程序".to_string()),
        }
    }

    pub fn finish(&self) -> Result<(), String> {
        self.protocol.write("commit", Message::Commit)?;
        expect(
            self.protocol
                .wait("done", HANDSHAKE_TIMEOUT, || self.ensure_active())?,
            Message::Done,
        )
    }

    pub fn restart_old(&self) -> Result<(), String> {
        self.protocol.write("restart", Message::Restart)?;
        expect(
            self.protocol
                .wait("done", HANDSHAKE_TIMEOUT, || self.ensure_active())?,
            Message::Done,
        )
    }
}

fn expect(actual: Message, expected: Message) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err("更新代理状态响应无效".to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrokerState {
    Waiting,
    Healthy,
    Stopped,
}

fn decision_allowed(state: BrokerState, command: &Message) -> bool {
    matches!(
        (state, command),
        (BrokerState::Healthy, Message::Commit)
            | (
                BrokerState::Waiting | BrokerState::Stopped,
                Message::Restart
            )
    )
}

fn pending_decision(protocol: &Protocol, state: BrokerState) -> Result<Option<Message>, String> {
    match protocol.read("restart")? {
        Some(command) => Ok(Some(command)),
        None if state != BrokerState::Stopped => protocol.read("commit"),
        None => Ok(None),
    }
}

struct Heartbeat {
    last_write: Option<Instant>,
    sequence: u64,
}

impl Heartbeat {
    fn refresh(&mut self, protocol: &Protocol) -> Result<(), String> {
        if self
            .last_write
            .is_some_and(|time| time.elapsed() < Duration::from_secs(1))
        {
            return Ok(());
        }
        self.sequence += 1;
        protocol.write_message(
            "heartbeat",
            Message::Heartbeat {
                pid: std::process::id(),
                sequence: self.sequence,
            },
            true,
        )?;
        self.last_write = Some(Instant::now());
        Ok(())
    }
}

pub fn run_broker(args: &[String]) -> Result<(), String> {
    ensure_unprivileged_update()?;
    if args.len() != 6 {
        return Err("更新重启代理参数无效".to_string());
    }
    let target = PathBuf::from(&args[2]);
    let new_exe = PathBuf::from(&args[3]);
    let parent = ProcessHandle::open(
        args[4]
            .parse::<u32>()
            .map_err(|_| "原启动器进程无效".to_string())?,
    )?;
    let protocol = Protocol::new(&new_exe, &args[5])?;
    if !target.is_absolute()
        || !crate::valid_update_health_marker(&new_exe.with_file_name("oaoi-update-ready"))
    {
        return Err("原用户更新会话路径无效".to_string());
    }
    let mut heartbeat = Heartbeat {
        last_write: None,
        sequence: 0,
    };
    heartbeat.refresh(&protocol)?;
    protocol.write("online", Message::Online)?;
    let helper = match protocol.wait("watch", SESSION_TIMEOUT, || parent.ensure_running())? {
        Message::Watch { handle } if handle != 0 && handle <= usize::MAX as u64 => {
            ProcessHandle(handle as usize as *mut c_void)
        }
        _ => return Err("更新助手监测句柄无效".to_string()),
    };
    helper.ensure_running()?;
    protocol.write("ready", Message::Ready)?;
    let mut child: Option<Child> = None;
    let result = broker_loop(
        &protocol,
        &helper,
        &parent,
        &target,
        &new_exe,
        &mut child,
        &mut heartbeat,
    );
    if let Some(child) = child.as_mut() {
        // 代理退出前尝试停止未提交的子进程。
        let _ = stop_child(child);
    }
    result
}

fn broker_loop(
    protocol: &Protocol,
    helper: &ProcessHandle,
    parent: &ProcessHandle,
    target: &Path,
    new_exe: &Path,
    child: &mut Option<Child>,
    heartbeat: &mut Heartbeat,
) -> Result<(), String> {
    let mut state = BrokerState::Waiting;
    let mut last_progress = Instant::now();
    let mut parent_exited = false;
    loop {
        heartbeat.refresh(protocol)?;
        helper.ensure_running()?;
        if protocol.read("cancel")?.is_some() {
            return Err("更新重启代理已取消".to_string());
        }
        if !parent_exited && parent.has_exited()? {
            protocol.write("parent-exited", Message::ParentExited)?;
            parent_exited = true;
            last_progress = Instant::now();
        }
        if parent_exited
            && state == BrokerState::Waiting
            && protocol.read("start")? == Some(Message::Start)
        {
            let marker = new_exe.with_file_name("oaoi-update-ready");
            let _ = std::fs::remove_file(&marker);
            match Command::new(target)
                .env("OAOI_UPDATE_HEALTH_MARKER", &marker)
                .spawn()
            {
                Ok(process) => {
                    *child = Some(process);
                    let health = wait_health(
                        child.as_mut().unwrap(),
                        &marker,
                        protocol,
                        helper,
                        heartbeat,
                    );
                    match health {
                        Ok(()) => {
                            state = BrokerState::Healthy;
                            protocol.write("health", Message::Healthy)?;
                        }
                        Err(reason) => match stop_child(child.as_mut().unwrap()) {
                            Ok(()) => {
                                *child = None;
                                state = BrokerState::Stopped;
                                protocol.write("health", Message::Stopped { reason })?;
                            }
                            Err(error) => {
                                protocol.write(
                                    "health",
                                    Message::Unsafe {
                                        reason: format!("{}；{}", reason, error),
                                    },
                                )?;
                                return Err(error);
                            }
                        },
                    }
                }
                Err(error) => {
                    state = BrokerState::Stopped;
                    protocol.write(
                        "health",
                        Message::Stopped {
                            reason: format!("以原用户启动新版失败: {}", error),
                        },
                    )?;
                }
            }
            last_progress = Instant::now();
        }
        if protocol.read("stop")? == Some(Message::Stop) && protocol.read("stopped")?.is_none() {
            if let Some(process) = child.as_mut() {
                if let Err(error) = stop_child(process) {
                    protocol.write(
                        "stopped",
                        Message::Unsafe {
                            reason: error.clone(),
                        },
                    )?;
                    return Err(error);
                }
            }
            *child = None;
            state = BrokerState::Stopped;
            protocol.write(
                "stopped",
                Message::Stopped {
                    reason: String::new(),
                },
            )?;
            last_progress = Instant::now();
        }
        // 停止后忽略旧的提交消息，仍允许回滚重启。
        let command = pending_decision(protocol, state)?;
        if let Some(command) = command {
            if !decision_allowed(state, &command) {
                return Err("更新代理收到了当前阶段不允许的命令".to_string());
            }
            if command == Message::Restart {
                *child = Some(
                    Command::new(target)
                        .env_remove("OAOI_UPDATE_HEALTH_MARKER")
                        .spawn()
                        .map_err(|error| format!("以原用户恢复旧版失败: {}", error))?,
                );
            }
            protocol.write("done", Message::Done)?;
            // 确认消息发布成功后才释放进程；异常退出的代理不会提前提交更新。
            *child = None;
            return Ok(());
        }
        if last_progress.elapsed() >= SESSION_TIMEOUT {
            return Err("等待更新助手命令超时".to_string());
        }
        std::thread::sleep(POLL);
    }
}

fn wait_health(
    child: &mut Child,
    marker: &Path,
    protocol: &Protocol,
    helper: &ProcessHandle,
    heartbeat: &mut Heartbeat,
) -> Result<(), String> {
    let start = Instant::now();
    let mut saw_ready = false;
    loop {
        heartbeat.refresh(protocol)?;
        helper.ensure_running()?;
        if protocol.read("stop")?.is_some() || protocol.read("cancel")?.is_some() {
            return Err("新版本启动已取消".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => return Err(format!("新版本提前退出: {}", status)),
            Ok(None) => {}
            Err(error) => return Err(format!("检查新版本进程失败: {}", error)),
        }
        let ready = match crate::read_update_marker_result(marker) {
            Some(Ok(())) => true,
            Some(Err(error)) => return Err(error),
            None => false,
        };
        if ready && saw_ready {
            return Ok(());
        }
        saw_ready = ready;
        if start.elapsed() >= Duration::from_secs(120) {
            return Err("等待新版本健康确认超时".to_string());
        }
        std::thread::sleep(POLL);
    }
}

fn stop_child(child: &mut Child) -> Result<(), String> {
    if child
        .try_wait()
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Ok(());
    }
    child
        .kill()
        .map_err(|error| format!("停止更新进程失败: {}", error))?;
    let start = Instant::now();
    loop {
        if child
            .try_wait()
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Ok(());
        }
        if start.elapsed() >= Duration::from_secs(10) {
            return Err("停止更新进程超时".to_string());
        }
        std::thread::sleep(POLL);
    }
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        token: *mut c_void,
        information_class: u32,
        information: *mut c_void,
        information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn GetCurrentProcess() -> *mut c_void;
    fn WaitForSingleObject(handle: *mut c_void, timeout: u32) -> u32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn MoveFileExW(source: *const u16, target: *const u16, flags: u32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

    struct TestSession(PathBuf);
    impl TestSession {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!(
                "oaoi-restart-test-{}-{:032x}",
                std::process::id(),
                rand::random::<u128>()
            ));
            std::fs::create_dir(&directory).unwrap();
            Self(directory)
        }
        fn protocol(&self) -> Protocol {
            Protocol::new(
                &self.0.join("oaoi.new.exe"),
                "0123456789abcdef0123456789abcdef",
            )
            .unwrap()
        }
    }
    impl Drop for TestSession {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn protocol_binds_messages_to_session_and_nonce() {
        let session = TestSession::new();
        let protocol = session.protocol();
        assert_eq!(protocol.read("ready").unwrap(), None);
        protocol.write("ready", Message::Ready).unwrap();
        assert_eq!(protocol.read("ready").unwrap(), Some(Message::Ready));
        let other = TestSession::new();
        assert_eq!(other.protocol().read("ready").unwrap(), None);
        std::fs::write(
            protocol.path("health"),
            br#"{"nonce":"different","message":"Healthy"}"#,
        )
        .unwrap();
        assert!(protocol.read("health").is_err());
    }

    #[test]
    fn protocol_rejects_invalid_paths_and_tokens() {
        let session = TestSession::new();
        assert!(Protocol::new(
            &session.0.join("other.exe"),
            "0123456789abcdef0123456789abcdef"
        )
        .is_err());
        assert!(Protocol::new(&session.0.join("oaoi.new.exe"), "../other").is_err());
        assert!(Protocol::new(
            Path::new("relative/oaoi.new.exe"),
            "0123456789abcdef0123456789abcdef"
        )
        .is_err());
    }

    #[test]
    fn unfinished_message_is_not_visible() {
        let session = TestSession::new();
        let protocol = session.protocol();
        std::fs::write(protocol.path("ready").with_extension("writing"), b"{").unwrap();
        assert_eq!(protocol.read("ready").unwrap(), None);
        assert!(protocol.write("ready", Message::Ready).is_err());
    }

    #[test]
    fn cancelled_or_dead_peer_never_waits_until_timeout() {
        let session = TestSession::new();
        let protocol = session.protocol();
        assert!(protocol
            .wait("ready", SESSION_TIMEOUT, || Err("peer died".to_string()))
            .unwrap_err()
            .contains("peer died"));
        protocol.write("cancel", Message::Cancel).unwrap();
        assert!(protocol
            .wait("ready", SESSION_TIMEOUT, || Ok(()))
            .unwrap_err()
            .contains("取消"));
    }

    #[test]
    fn rollback_requires_stopped_child_and_commit_requires_health() {
        assert!(decision_allowed(BrokerState::Waiting, &Message::Restart));
        assert!(decision_allowed(BrokerState::Stopped, &Message::Restart));
        assert!(!decision_allowed(BrokerState::Healthy, &Message::Restart));
        assert!(decision_allowed(BrokerState::Healthy, &Message::Commit));
        assert!(!decision_allowed(BrokerState::Waiting, &Message::Commit));
        assert!(!decision_allowed(BrokerState::Stopped, &Message::Commit));
        assert!(!decision_allowed(BrokerState::Waiting, &Message::Start));
    }

    #[test]
    fn stopped_commit_can_be_followed_by_rollback_restart() {
        let session = TestSession::new();
        let protocol = session.protocol();
        protocol.write("commit", Message::Commit).unwrap();
        assert_eq!(
            pending_decision(&protocol, BrokerState::Healthy).unwrap(),
            Some(Message::Commit)
        );
        assert_eq!(
            pending_decision(&protocol, BrokerState::Stopped).unwrap(),
            None
        );
        protocol.write("restart", Message::Restart).unwrap();
        assert_eq!(
            pending_decision(&protocol, BrokerState::Stopped).unwrap(),
            Some(Message::Restart)
        );
    }

    #[test]
    fn completed_response_remains_readable_after_peer_exit() {
        let session = TestSession::new();
        let protocol = session.protocol();
        protocol.write("done", Message::Done).unwrap();
        assert_eq!(
            protocol
                .wait("done", HANDSHAKE_TIMEOUT, || Err("peer exited".to_string()))
                .unwrap(),
            Message::Done
        );
    }

    #[test]
    fn broker_heartbeat_requires_progress_and_matching_process() {
        let session = TestSession::new();
        let protocol = session.protocol();
        let client = RestartClient {
            protocol: protocol.clone(),
            broker_pid: std::process::id(),
            last_sequence: Cell::new(0),
            last_heartbeat: Cell::new(Instant::now()),
        };
        let mut heartbeat = Heartbeat {
            last_write: None,
            sequence: 0,
        };
        heartbeat.refresh(&protocol).unwrap();
        assert!(client.ensure_active().is_ok());
        client
            .last_heartbeat
            .set(Instant::now() - Duration::from_secs(11));
        assert!(client.ensure_active().unwrap_err().contains("停止响应"));
        heartbeat.last_write = None;
        heartbeat.refresh(&protocol).unwrap();
        assert!(client.ensure_active().is_ok());
        protocol
            .write_message(
                "heartbeat",
                Message::Heartbeat {
                    pid: 0,
                    sequence: 3,
                },
                true,
            )
            .unwrap();
        assert!(client.ensure_active().unwrap_err().contains("心跳无效"));
    }

    #[test]
    fn 长临时目录的心跳可以首次发布并连续替换() {
        for minimum in [230, 280] {
            let directory =
                crate::windows_paths::test_support::LongPathDirectory::with_minimum_length(
                    "heartbeat",
                    minimum,
                );
            if minimum == 230 {
                assert!(
                    directory
                        .path
                        .join("oaoi-updater.exe")
                        .as_os_str()
                        .encode_wide()
                        .count()
                        < 260
                );
            }
            let protocol = Protocol::new(
                &directory.path.join("oaoi.new.exe"),
                "0123456789abcdef0123456789abcdef",
            )
            .unwrap();
            let temporary = protocol.path("heartbeat").with_extension("writing");
            assert!(temporary.as_os_str().encode_wide().count() > 260);
            assert_eq!(protocol.read("heartbeat").unwrap(), None);
            let mut heartbeat = Heartbeat {
                last_write: None,
                sequence: 0,
            };
            for sequence in 1..=3 {
                heartbeat.last_write = None;
                heartbeat.refresh(&protocol).unwrap();
                assert_eq!(
                    protocol.read("heartbeat").unwrap(),
                    Some(Message::Heartbeat {
                        pid: std::process::id(),
                        sequence,
                    })
                );
                assert!(!temporary.exists());
                assert_eq!(std::fs::read_dir(&directory.path).unwrap().count(), 1);
            }
            protocol.write("online", Message::Online).unwrap();
            assert_eq!(protocol.read("online").unwrap(), Some(Message::Online));
        }
    }

    #[test]
    fn parent_exit_requires_its_own_confirmation() {
        let session = TestSession::new();
        let protocol = session.protocol();
        protocol.write("ready", Message::Ready).unwrap();
        assert!(protocol
            .wait("parent-exited", Duration::ZERO, || Ok(()))
            .is_err());
        protocol
            .write("parent-exited", Message::ParentExited)
            .unwrap();
        assert_eq!(
            protocol
                .wait("parent-exited", Duration::ZERO, || Err(
                    "peer exited".to_string()
                ))
                .unwrap(),
            Message::ParentExited
        );
    }

    #[test]
    fn protocol_never_accepts_arbitrary_executable_commands() {
        let session = TestSession::new();
        let protocol = session.protocol();
        std::fs::write(protocol.path("start"), br#"{"nonce":"0123456789abcdef0123456789abcdef","message":{"Execute":{"path":"other.exe"}}}"#).unwrap();
        assert!(protocol.read("start").is_err());
    }
}
