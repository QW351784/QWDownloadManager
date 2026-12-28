//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-process-manager.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::feature_report::{build_feature_report, EngineFeatureReport};
use crate::engines::motrix::process_inspector::{Aria2ProcessInspector, InspectedProcess};
use crate::engines::motrix::process_output::{Aria2OutputRecord, Aria2ProcessOutput, OutputStream};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// aria2.shutdown 会在 3 秒后停机，留出最终刷盘时间。
const RPC_SHUTDOWN_GRACE_MS: u64 = 8_000;
const OWNER_RECORD_VERSION: u32 = 1;
const STDERR_TAIL_LIMIT: usize = 32 * 1024;
const DEFAULT_PROBE_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_PROBE_RETRY_DELAYS_MS: [u64; 3] = [200, 500, 1000];
const WINDOWS_PROBE_RETRY_DELAYS_MS: [u64; 3] = [200, 1500, 5000];

const OWNER_MARKER_PREFIXES: &[&str] = &["--conf-path=", "--save-session=", "--sqlite3-db-path="];

const REDACTED_ARG_PREFIXES: &[&str] = &[
    "--rpc-secret=",
    "--all-proxy=",
    "--http-proxy-user=",
    "--http-proxy-passwd=",
    "--https-proxy-user=",
    "--https-proxy-passwd=",
    "--ftp-proxy-user=",
    "--ftp-proxy-passwd=",
    "--all-proxy-user=",
    "--all-proxy-passwd=",
];

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EngineProcessOwnership {
    CurrentApp,
    VerifiedOrphan,
    ExternalAria2,
    Other,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EngineProcessInfo {
    pub pid: u32,
    pub name: String,
    pub executable_name: Option<String>,
    pub ownership: EngineProcessOwnership,
    pub safe_to_terminate: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OwnerRecord {
    pub version: u32,
    pub pid: u32,
    pub binary_path: String,
    pub rpc_port: u16,
    pub argument_markers: Vec<String>,
    pub started_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aria2ProbeError {
    pub probe_code: String,
    pub message: String,
}

impl std::fmt::Display for Aria2ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Aria2ProbeError {}

#[derive(Clone, Debug)]
pub struct ExpectedAria2Process {
    pub binary_path: String,
    pub args: Vec<String>,
}

pub type ExitHandler = Arc<dyn Fn(Option<i32>, Option<String>) + Send + Sync>;
pub type ErrorHandler = Arc<dyn Fn(String) + Send + Sync>;

pub fn redact_args(args: &[String]) -> Vec<String> {
    args.iter()
        .map(|arg| {
            match REDACTED_ARG_PREFIXES
                .iter()
                .find(|prefix| arg.starts_with(**prefix))
            {
                Some(prefix) => format!("{prefix}<redacted>"),
                None => arg.clone(),
            }
        })
        .collect()
}

pub fn redact_sensitive_text(text: &str, args: &[String]) -> String {
    let mut redacted = text.to_string();
    let mut values: Vec<(&str, String)> = Vec::new();
    for arg in args {
        if let Some(prefix) = REDACTED_ARG_PREFIXES
            .iter()
            .find(|prefix| arg.starts_with(**prefix))
        {
            let value = arg[prefix.len()..].to_string();
            redacted = redacted.replace(arg.as_str(), &format!("{prefix}<redacted>"));
            if !value.is_empty() {
                values.push(("*", value));
            }
        }
    }
    values.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    for (_, value) in values {
        redacted = redacted.replace(&value, "<redacted>");
    }
    redacted
}

fn transient_probe_code(code: &str) -> bool {
    matches!(
        code,
        "EBUSY" | "EACCES" | "EPERM" | "ETXTBSY" | "EAGAIN" | "EMFILE" | "ENFILE" | "ETIMEDOUT"
    )
}

fn windows_transient_probe_code(code: &str) -> bool {
    matches!(code, "UNKNOWN" | "0xC0000022" | "0xC0000043" | "0xC0000142")
}

fn io_error_code(error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::TimedOut {
        return "ETIMEDOUT".into();
    }
    if error.kind() == std::io::ErrorKind::NotFound {
        return "ENOENT".into();
    }
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return "EACCES".into();
    }
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return "EAGAIN".into();
    }
    #[cfg(unix)]
    if let Some(code) = error.raw_os_error() {
        return match code {
            1 => "EPERM".into(),
            2 => "ENOENT".into(),
            11 => "EAGAIN".into(),
            13 => "EACCES".into(),
            16 => "EBUSY".into(),
            23 => "ENFILE".into(),
            24 => "EMFILE".into(),
            26 => "ETXTBSY".into(),
            other => format!("ERRNO_{other}"),
        };
    }
    "UNKNOWN".into()
}

fn delay(ms: u64) {
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

fn parse_version_output(stdout: &str) -> Option<EngineFeatureReport> {
    let version_re = Regex::new(r"aria2 version (\S+)").ok()?;
    let version = version_re.captures(stdout)?.get(1)?.as_str().to_string();
    let features_re = Regex::new(r"Enabled Features:\s*(.+)").ok()?;
    let features = features_re
        .captures(stdout)
        .and_then(|c| c.get(1))
        .map(|m| {
            m.as_str()
                .split(',')
                .map(|f| f.trim().to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(build_feature_report(&version, features))
}

struct RunningChild {
    pid: u32,
    child: Mutex<Child>,
}

struct SharedState {
    running: AtomicBool,
    pid: Mutex<Option<u32>>,
    exit_lock: Mutex<u64>,
    exit_cv: Condvar,
    recent_stderr: Mutex<String>,
    output_generation: AtomicU64,
    output_closed: Mutex<bool>,
    output_closed_cv: Condvar,
    on_exit: Mutex<Option<ExitHandler>>,
    on_error: Mutex<Option<ErrorHandler>>,
}

pub struct Aria2ProcessManager {
    ownership_file_path: Option<String>,
    inspector: Aria2ProcessInspector,
    probe_timeout_ms: u64,
    probe_retry_delays_ms: Vec<u64>,
    shared: Arc<SharedState>,
    current: Mutex<Option<Arc<RunningChild>>>,
}

impl Default for Aria2ProcessManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Aria2ProcessManager {
    pub fn new() -> Self {
        let windows = cfg!(windows);
        Self::with_options(
            None,
            Aria2ProcessInspector::default(),
            DEFAULT_PROBE_TIMEOUT_MS,
            if windows {
                WINDOWS_PROBE_RETRY_DELAYS_MS.to_vec()
            } else {
                DEFAULT_PROBE_RETRY_DELAYS_MS.to_vec()
            },
        )
    }

    pub fn with_options(
        ownership_file_path: Option<String>,
        inspector: Aria2ProcessInspector,
        probe_timeout_ms: u64,
        probe_retry_delays_ms: Vec<u64>,
    ) -> Self {
        Self {
            ownership_file_path,
            inspector,
            probe_timeout_ms,
            probe_retry_delays_ms,
            shared: Arc::new(SharedState {
                running: AtomicBool::new(false),
                pid: Mutex::new(None),
                exit_lock: Mutex::new(0),
                exit_cv: Condvar::new(),
                recent_stderr: Mutex::new(String::new()),
                output_generation: AtomicU64::new(0),
                output_closed: Mutex::new(true),
                output_closed_cv: Condvar::new(),
                on_exit: Mutex::new(None),
                on_error: Mutex::new(None),
            }),
            current: Mutex::new(None),
        }
    }

    pub fn set_on_exit(&self, handler: ExitHandler) {
        *self.shared.on_exit.lock().unwrap() = Some(handler);
    }

    pub fn set_on_error(&self, handler: ErrorHandler) {
        *self.shared.on_error.lock().unwrap() = Some(handler);
    }

    /// 等待启动输出关闭，最多 250ms；防止继承管道的子孙进程拖延失败报告。
    pub fn drain_startup_output(&self) {
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut closed = self.shared.output_closed.lock().unwrap();
        while !*closed {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = self
                .shared
                .output_closed_cv
                .wait_timeout(closed, deadline - now)
                .unwrap();
            closed = guard;
        }
    }

    pub fn probe(&self, binary_path: &str) -> Result<EngineFeatureReport, Aria2ProbeError> {
        let max_attempts = 1 + self.probe_retry_delays_ms.len();
        let mut version_output: Option<String> = None;
        for attempt in 1..=max_attempts {
            match self.exec_for_output(binary_path, &["--version"]) {
                Ok(output) => {
                    version_output = Some(output);
                    break;
                }
                Err((code, message)) => {
                    let retry_delay = self.probe_retry_delays_ms.get(attempt - 1).copied();
                    let retryable = transient_probe_code(&code)
                        || (cfg!(windows) && windows_transient_probe_code(&code));
                    if let Some(retry_delay) = retry_delay.filter(|_| retryable) {
                        delay(retry_delay);
                        continue;
                    }
                    return Err(Aria2ProbeError {
                        probe_code: code.clone(),
                        message: format!(
                            "Failed to probe aria2 binary at {binary_path} ({code}): {message}"
                        ),
                    });
                }
            }
        }
        match version_output.as_deref().and_then(parse_version_output) {
            Some(report) => Ok(report),
            None => Err(Aria2ProbeError {
                probe_code: "INVALID_VERSION_OUTPUT".into(),
                message: format!("Unrecognized aria2 version output from {binary_path}"),
            }),
        }
    }

    fn exec_for_output(
        &self,
        binary_path: &str,
        args: &[&str],
    ) -> Result<String, (String, String)> {
        let mut child = Command::new(binary_path)
            .args(args)
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| (io_error_code(&error), error.to_string()))?;
        let stdout = child.stdout.take();
        let reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut out) = stdout {
                let _ = out.read_to_end(&mut buffer);
            }
            buffer
        });
        let start = Instant::now();
        let timeout = Duration::from_millis(self.probe_timeout_ms);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let buffer = reader.join().unwrap_or_default();
                    if status.success() {
                        return Ok(String::from_utf8_lossy(&buffer).into_owned());
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::process::ExitStatusExt;
                        if let Some(signal) = status.signal() {
                            return Err((
                                format!("SIG_{signal}"),
                                format!("terminated by signal {signal}"),
                            ));
                        }
                    }
                    let code = status.code().unwrap_or(-1);
                    if cfg!(windows) && (code as u32) >= 0x8000_0000 {
                        return Err((format!("0x{:X}", code as u32), format!("exit code {code}")));
                    }
                    return Err((format!("EXIT_{code}"), format!("exit code {code}")));
                }
                Ok(None) => {
                    if start.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = reader.join();
                        return Err(("ETIMEDOUT".into(), "probe timed out".into()));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err((io_error_code(&error), error.to_string()));
                }
            }
        }
    }

    pub fn spawn(
        &self,
        binary_path: &str,
        args: &[String],
        env: Option<HashMap<String, String>>,
    ) -> Result<(), String> {
        *self.shared.recent_stderr.lock().unwrap() = String::new();
        let generation = self.shared.output_generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self.shared.output_closed.lock().unwrap() = false;

        let mut command = Command::new(binary_path);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(env) = env {
            command.env_clear();
            command.envs(env);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                *self.shared.output_closed.lock().unwrap() = true;
                self.shared.output_closed_cv.notify_all();
                if let Some(handler) = self.shared.on_error.lock().unwrap().clone() {
                    handler(redact_sensitive_text(&error.to_string(), args));
                }
                return Err(redact_sensitive_text(&error.to_string(), args));
            }
        };
        let pid = child.id();
        if pid == 0 {
            return Err("aria2 process failed to assign a PID".into());
        }
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let shared = Arc::clone(&self.shared);
        let args_vec = args.to_vec();

        let spawn_reader = |stream: OutputStream,
                            pipe: Option<Box<dyn Read + Send>>,
                            shared: Arc<SharedState>,
                            generation: u64| {
            let args_for_redact = args_vec.clone();
            std::thread::spawn(move || {
                let Some(mut pipe) = pipe else {
                    return;
                };
                let mut output = Aria2ProcessOutput::new(
                    stream,
                    move |record: Aria2OutputRecord| {
                        if stream == OutputStream::Stderr
                            && shared.output_generation.load(Ordering::SeqCst) == generation
                        {
                            let mut tail = shared.recent_stderr.lock().unwrap();
                            tail.push_str(&record.fields.data);
                            tail.push('\n');
                            if tail.len() > STDERR_TAIL_LIMIT {
                                let cut = tail.len() - STDERR_TAIL_LIMIT;
                                let new_tail = tail[cut..].to_string();
                                *tail = new_tail;
                            }
                        }
                    },
                    move |text| redact_sensitive_text(text, &args_for_redact),
                );
                let mut buffer = [0u8; 8192];
                loop {
                    match pipe.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => output.write(&buffer[..n]),
                    }
                }
                output.end();
            })
        };
        let stdout_handle = spawn_reader(
            OutputStream::Stdout,
            stdout.map(|s| Box::new(s) as Box<dyn Read + Send>),
            Arc::clone(&shared),
            generation,
        );
        let stderr_handle = spawn_reader(
            OutputStream::Stderr,
            stderr.map(|s| Box::new(s) as Box<dyn Read + Send>),
            Arc::clone(&shared),
            generation,
        );

        // 管道读取线程结束后再标记输出关闭。
        let shared_join = Arc::clone(&shared);
        std::thread::spawn(move || {
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            *shared_join.output_closed.lock().unwrap() = true;
            shared_join.output_closed_cv.notify_all();
        });

        let running_child = Arc::new(RunningChild {
            pid,
            child: Mutex::new(child),
        });
        *self.current.lock().unwrap() = Some(Arc::clone(&running_child));
        *self.shared.pid.lock().unwrap() = Some(pid);
        self.shared.running.store(true, Ordering::SeqCst);

        if let Err(error) = self.write_ownership_record(pid, binary_path, args) {
            let _ = error;
        }

        let shared_exit = Arc::clone(&self.shared);
        let ownership_path = self.ownership_file_path.clone();
        let binary_owned = binary_path.to_string();
        std::thread::spawn(move || {
            let status = running_child.child.lock().unwrap().wait();
            let code = status.as_ref().ok().and_then(|s| s.code());
            let signal = {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    status
                        .as_ref()
                        .ok()
                        .and_then(|s| s.signal())
                        .map(|s| s.to_string())
                }
                #[cfg(not(unix))]
                {
                    let _ = &status;
                    None::<String>
                }
            };
            let was_current = shared_exit
                .pid
                .lock()
                .unwrap()
                .map(|p| p == pid)
                .unwrap_or(false);
            if was_current {
                *shared_exit.pid.lock().unwrap() = None;
                shared_exit.running.store(false, Ordering::SeqCst);
                let mut guard = shared_exit.exit_lock.lock().unwrap();
                *guard += 1;
                shared_exit.exit_cv.notify_all();
                drop(guard);
                if let Some(path) = ownership_path {
                    let _ = clear_ownership_record_at(&path, pid);
                }
                let _ = binary_owned;
                if let Some(handler) = shared_exit.on_exit.lock().unwrap().clone() {
                    handler(code, signal);
                }
            }
        });
        Ok(())
    }

    fn wait_exit_for(&self, pid: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.shared.exit_lock.lock().unwrap();
        loop {
            let still_current = *self.shared.pid.lock().unwrap() == Some(pid);
            if !still_current {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .shared
                .exit_cv
                .wait_timeout(guard, deadline - now)
                .unwrap();
            guard = next;
        }
    }

    fn signal_pid(&self, pid: u32, force: bool) -> bool {
        #[cfg(unix)]
        {
            let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
            unsafe { libc::kill(pid as libc::pid_t, signal) == 0 }
        }
        #[cfg(windows)]
        {
            let mut command = Command::new("taskkill");
            command.args(["/PID", &pid.to_string()]);
            if force {
                command.arg("/F");
            }
            command.status().map(|s| s.success()).unwrap_or(false)
        }
    }

    pub fn graceful_stop(
        &self,
        timeout_ms: u64,
        request_shutdown: Option<&dyn Fn()>,
    ) -> Result<(), String> {
        let Some(pid) = self.get_pid() else {
            return Ok(());
        };
        if !self.is_running() {
            return Ok(());
        }
        if let Some(request_shutdown) = request_shutdown {
            request_shutdown();
            self.wait_exit_for(pid, Duration::from_millis(RPC_SHUTDOWN_GRACE_MS));
            if self.get_pid() != Some(pid) || !self.is_running() {
                return Ok(());
            }
        }
        let _ = self.signal_pid(pid, false);
        if self.wait_exit_for(pid, Duration::from_millis(timeout_ms)) {
            return Ok(());
        }
        if !self.signal_pid(pid, true) {
            return Err("Download engine did not exit after force termination".into());
        }
        if self.wait_exit_for(pid, Duration::from_millis(5_000)) {
            Ok(())
        } else {
            Err("Download engine did not exit after force termination".into())
        }
    }

    pub fn kill(&self) {
        if !self.is_running() {
            return;
        }
        if let Some(pid) = self.get_pid() {
            let _ = self.signal_pid(pid, true);
        }
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }

    pub fn get_pid(&self) -> Option<u32> {
        *self.shared.pid.lock().unwrap()
    }

    pub fn get_recent_stderr(&self) -> String {
        self.shared.recent_stderr.lock().unwrap().clone()
    }

    pub fn inspect_port(
        &self,
        port: u16,
        expected: &ExpectedAria2Process,
    ) -> Option<EngineProcessInfo> {
        let inspected = self.inspector.inspect_listening_port(port)?;
        let current_pid = self.get_pid();
        if self.is_running() && current_pid == Some(inspected.pid) {
            return Some(self.to_process_info(
                &inspected,
                EngineProcessOwnership::CurrentApp,
                true,
            ));
        }
        let record = self.read_ownership_record();
        let executable_matches = executable_matches(&inspected, &expected.binary_path);
        let launch_fingerprint_matches =
            launch_fingerprint_matches(inspected.command_line.as_deref(), &expected.args);
        let record_matches = record
            .as_ref()
            .map(|record| {
                record.pid == inspected.pid
                    && record.rpc_port == port
                    && same_path(&record.binary_path, &expected.binary_path)
                    && record
                        .argument_markers
                        .iter()
                        .all(|marker| expected.args.contains(marker))
            })
            .unwrap_or(false);
        let expected_uses_rpc_secret = expected
            .args
            .iter()
            .any(|arg| arg.starts_with("--rpc-secret="));
        let identity_matches = record_matches || (expected_uses_rpc_secret && executable_matches);
        if is_aria2(&inspected) && identity_matches && launch_fingerprint_matches {
            return Some(self.to_process_info(
                &inspected,
                EngineProcessOwnership::VerifiedOrphan,
                true,
            ));
        }
        if is_aria2(&inspected) {
            return Some(self.to_process_info(
                &inspected,
                EngineProcessOwnership::ExternalAria2,
                false,
            ));
        }
        let ownership = if inspected.name == "unknown" {
            EngineProcessOwnership::Unknown
        } else {
            EngineProcessOwnership::Other
        };
        Some(self.to_process_info(&inspected, ownership, false))
    }

    pub fn force_terminate_verified(
        &self,
        expected_pid: u32,
        port: u16,
        expected: &ExpectedAria2Process,
    ) -> Result<(), String> {
        let process_info = self.inspect_port(port, expected);
        let Some(process_info) = process_info else {
            return Err("The process changed or is not verified as Motrix-owned".into());
        };
        if process_info.pid != expected_pid || !process_info.safe_to_terminate {
            return Err("The process changed or is not verified as Motrix-owned".into());
        }
        if process_info.ownership == EngineProcessOwnership::CurrentApp
            && self.get_pid() == Some(expected_pid)
        {
            self.kill();
        } else {
            self.inspector.force_terminate(expected_pid)?;
        }
        let deadline = Instant::now() + Duration::from_millis(5_000);
        while self.inspector.is_alive(expected_pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if self.inspector.is_alive(expected_pid) {
            return Err(format!(
                "aria2 process {expected_pid} did not exit after force termination"
            ));
        }
        if let Some(path) = &self.ownership_file_path {
            clear_ownership_record_at(path, expected_pid)?;
        }
        Ok(())
    }

    fn to_process_info(
        &self,
        inspected: &InspectedProcess,
        ownership: EngineProcessOwnership,
        safe_to_terminate: bool,
    ) -> EngineProcessInfo {
        EngineProcessInfo {
            pid: inspected.pid,
            name: inspected.name.clone(),
            executable_name: inspected.executable_path.as_deref().and_then(|path| {
                Path::new(path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(|s| s.to_string())
            }),
            ownership,
            safe_to_terminate,
        }
    }

    fn write_ownership_record(
        &self,
        pid: u32,
        binary_path: &str,
        args: &[String],
    ) -> Result<(), String> {
        let Some(path) = &self.ownership_file_path else {
            return Ok(());
        };
        let port_arg = args
            .iter()
            .find(|arg| arg.starts_with("--rpc-listen-port="));
        let rpc_port: u16 = port_arg
            .and_then(|arg| arg["--rpc-listen-port=".len()..].parse().ok())
            .ok_or_else(|| "Invalid ownership record".to_string())?;
        let record = OwnerRecord {
            version: OWNER_RECORD_VERSION,
            pid,
            binary_path: binary_path.to_string(),
            rpc_port,
            argument_markers: owner_markers(args),
            started_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        };
        validate_owner_record(&record)?;
        write_ownership_record_at(path, &record)
    }

    fn read_ownership_record(&self) -> Option<OwnerRecord> {
        let path = self.ownership_file_path.as_ref()?;
        read_ownership_record_at(path)
    }
}

fn owner_markers(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|arg| {
            OWNER_MARKER_PREFIXES
                .iter()
                .any(|prefix| arg.starts_with(prefix))
        })
        .cloned()
        .collect()
}

fn validate_owner_record(record: &OwnerRecord) -> Result<(), String> {
    if record.version != OWNER_RECORD_VERSION
        || record.pid == 0
        || record.binary_path.is_empty()
        || record.rpc_port == 0
        || record.argument_markers.is_empty()
        || record.started_at == 0
    {
        return Err("Invalid ownership record".into());
    }
    Ok(())
}

fn write_ownership_record_at(path: &str, record: &OwnerRecord) -> Result<(), String> {
    let contents = serde_json::to_string(record).map_err(|e| e.to_string())?;
    let temp = format!("{path}.tmp-{}", std::process::id());
    std::fs::write(&temp, contents).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.to_string());
    }
    Ok(())
}

fn read_ownership_record_at(path: &str) -> Option<OwnerRecord> {
    let text = std::fs::read_to_string(path).ok()?;
    let record: OwnerRecord = serde_json::from_str(&text).ok()?;
    validate_owner_record(&record).ok()?;
    Some(record)
}

fn clear_ownership_record_at(path: &str, expected_pid: u32) -> Result<(), String> {
    if let Some(current) = read_ownership_record_at(path) {
        if current.pid != expected_pid {
            return Ok(());
        }
    }
    let _ = std::fs::remove_file(path);
    Ok(())
}

fn is_aria2(inspected: &InspectedProcess) -> bool {
    let pattern = Regex::new(r"(?i)(^|[/\\])aria2c(?:\.exe)?$").unwrap();
    pattern.is_match(&inspected.name)
        || inspected
            .executable_path
            .as_deref()
            .map(|path| pattern.is_match(path))
            .unwrap_or(false)
}

fn executable_matches(inspected: &InspectedProcess, expected_path: &str) -> bool {
    if let Some(executable_path) = &inspected.executable_path {
        return same_path(executable_path, expected_path);
    }
    inspected
        .command_line
        .as_deref()
        .map(|line| line.contains(expected_path))
        .unwrap_or(false)
}

fn launch_fingerprint_matches(command_line: Option<&str>, expected_args: &[String]) -> bool {
    let Some(command_line) = command_line else {
        return false;
    };
    let marker_matches = owner_markers(expected_args)
        .iter()
        .filter(|marker| command_line.contains(marker.as_str()))
        .count();
    let secret = expected_args
        .iter()
        .find(|arg| arg.starts_with("--rpc-secret="));
    let authentication_mode_matches = match secret {
        Some(secret) => command_line.contains(secret.as_str()),
        None => {
            let pattern = Regex::new(r#"(?:^|[\s"'])--rpc-secret(?:=|\s)"#).unwrap();
            !pattern.is_match(command_line)
        }
    };
    marker_matches >= 2 && authentication_mode_matches
}

fn same_path(left: &str, right: &str) -> bool {
    let normalize = |value: &str| {
        let normalized = Path::new(value);
        let normalized = normalized.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            normalized.to_lowercase()
        } else {
            normalized
        }
    };
    normalize(left) == normalize(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sensitive_args_and_text() {
        let args = vec![
            "--conf-path=/tmp/a.conf".to_string(),
            "--rpc-secret=topsecret".to_string(),
            "--all-proxy=http://u:p@host:1".to_string(),
        ];
        assert_eq!(
            redact_args(&args),
            vec![
                "--conf-path=/tmp/a.conf",
                "--rpc-secret=<redacted>",
                "--all-proxy=<redacted>"
            ]
        );
        let text = "fail topsecret --all-proxy=http://u:p@host:1 http://u:p@host:1";
        assert_eq!(
            redact_sensitive_text(text, &args),
            "fail <redacted> --all-proxy=<redacted> <redacted>"
        );
    }

    #[test]
    fn parses_version_output() {
        let output = "aria2 version 1.37.0\nEnabled Features: Async DNS, BitTorrent, SQLite3-Persistence, HTTPS\n";
        let report = parse_version_output(output).unwrap();
        assert_eq!(report.version, "1.37.0");
        assert!(report.has_sqlite_persistence);
        assert!(parse_version_output("garbage").is_none());
    }

    #[test]
    fn validates_and_roundtrips_owner_record() {
        let dir = std::env::temp_dir().join(format!("qw-motrix-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("owner.json");
        let path_s = path.to_string_lossy().into_owned();
        let record = OwnerRecord {
            version: 1,
            pid: 123,
            binary_path: "/bin/aria2c".into(),
            rpc_port: 16800,
            argument_markers: vec!["--conf-path=/tmp/a".into()],
            started_at: 1_700_000_000_000,
        };
        write_ownership_record_at(&path_s, &record).unwrap();
        assert_eq!(read_ownership_record_at(&path_s), Some(record.clone()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        clear_ownership_record_at(&path_s, 999).unwrap();
        assert!(read_ownership_record_at(&path_s).is_some());
        clear_ownership_record_at(&path_s, 123).unwrap();
        assert!(read_ownership_record_at(&path_s).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_fingerprint_and_aria2_matching() {
        let args = vec![
            "--conf-path=/tmp/aria.conf".into(),
            "--save-session=/tmp/s.session".into(),
            "--rpc-secret=abc".into(),
        ];
        assert!(launch_fingerprint_matches(
            Some(
                "aria2c --conf-path=/tmp/aria.conf --save-session=/tmp/s.session --rpc-secret=abc"
            ),
            &args
        ));
        assert!(!launch_fingerprint_matches(
            Some(
                "aria2c --conf-path=/tmp/aria.conf --save-session=/tmp/s.session --rpc-secret=zzz"
            ),
            &args
        ));
        let no_secret_args = vec!["--conf-path=/tmp/a".into(), "--save-session=/tmp/s".into()];
        assert!(launch_fingerprint_matches(
            Some("aria2c --conf-path=/tmp/a --save-session=/tmp/s"),
            &no_secret_args
        ));
        assert!(!launch_fingerprint_matches(
            Some("aria2c --conf-path=/tmp/a --save-session=/tmp/s --rpc-secret=x"),
            &no_secret_args
        ));
        let inspected = InspectedProcess {
            pid: 1,
            name: "aria2c".into(),
            executable_path: Some("/usr/bin/aria2c".into()),
            command_line: None,
        };
        assert!(is_aria2(&inspected));
    }

    #[test]
    fn probe_missing_binary_reports_code_without_retry_delays() {
        let manager =
            Aria2ProcessManager::with_options(None, Aria2ProcessInspector::default(), 2000, vec![]);
        let error = manager.probe("/definitely/not/aria2c").unwrap_err();
        assert_eq!(error.probe_code, "ENOENT");
        assert!(error.message.contains("Failed to probe aria2 binary"));
    }
}
