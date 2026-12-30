//! 逐行移植自 Ghost Downloader 3 `features/http_pack/task.py` 的执行层。
//!
//! 覆盖 `run` / `_supervise` / `_runSubworker` / `_autoSpeedUp` / `_reassignSubworker`：
//! - Range 未知长度探测、Range 已知长度分段、无 Range 单流三条分支；
//! - 分片右侧空分片并入、慢分片再拆分、自动加速判定；
//! - 每秒写回 24 字节 `.ghd` 断点记录；
//! - Range 失败降级单流、续传范围不匹配时重下、永久错误/磁盘错误分类。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, Response};

use super::http::{
    is_cloudflare_mitigated, is_permanent_status, match_range, HttpSubworker, HttpTaskStep, UNKNOWN,
};
use super::task::{TaskError, TaskStatus};
use crate::engines::timeout_reader::TimeoutReader;

/// `STREAM_READ_TIMEOUT`（秒）：单次读取无进展上限。
const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// `MAX_BAD_RANGE_RESPONSES`
const MAX_BAD_RANGE_RESPONSES: i32 = 3;
/// `cfg.maxReassignSize` 默认 512KB
const MAX_REASSIGN_SIZE_KB: i64 = 512;
const RETRY_DELAY: Duration = Duration::from_secs(5);
const READ_BUFFER: usize = 256 * 1024;

/// 执行期回调。Python 里对应 `reportSpeed` / `waitForSpeedLimit` / `finish`。
#[derive(Clone)]
pub struct RunHooks {
    /// 每读到一块数据调用一次，参数是字节数（对应 `_reportSpeed`）。
    pub report_speed: Arc<dyn Fn(u64) + Send + Sync>,
    /// 每读到一块数据调用一次，用于限速等待（对应 `_waitForSpeedLimit`）。
    pub wait_speed_limit: Arc<dyn Fn() + Send + Sync>,
    /// 返回 true 表示暂停/取消；读循环在下一个数据块收尾。
    pub cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    /// 每秒回调一次：已收字节、瞬时速度、进度百分比。
    pub progress: Arc<dyn Fn(u64, u64, f64) + Send + Sync>,
    /// `cfg.autoSpeedUp`，默认 true。
    pub auto_speed_up: bool,
}

impl Default for RunHooks {
    fn default() -> Self {
        Self {
            report_speed: Arc::new(|_| {}),
            wait_speed_limit: Arc::new(|| {}),
            cancelled: Arc::new(|| false),
            progress: Arc::new(|_, _, _| {}),
            auto_speed_up: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Completed,
    Cancelled,
}

/// `FileWriter` 的精简等价实现：按偏移写、可截断、可 flush。
///
/// 上游用单线程执行器排队写；Rust 这里用互斥文件句柄串行化，
/// 语义保持“任意线程按绝对偏移写入同一文件”。
struct GhostWriter {
    file: Mutex<File>,
}

impl GhostWriter {
    fn open(path: &PathBuf) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)?;
        Ok(Self {
            file: Mutex::new(file),
        })
    }

    fn write(&self, offset: i64, data: &[u8]) -> std::io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut file = self.file.lock().unwrap();
        file.seek(SeekFrom::Start(offset.max(0) as u64))?;
        file.write_all(data)
    }

    fn truncate(&self, size: i64) -> std::io::Result<()> {
        let file = self.file.lock().unwrap();
        file.set_len(size.max(0) as u64)
    }

    fn flush(&self) -> std::io::Result<()> {
        let mut file = self.file.lock().unwrap();
        file.flush()
    }
}

struct ActiveGuard(Arc<Ctx>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Cell {
    inner: Mutex<HttpSubworker>,
    /// 串行化“检查归属 + 写入 + 推进 received_bytes”，与接管/并入操作互斥。
    io: Mutex<()>,
    runtime: Mutex<CellRuntime>,
}

#[derive(Default)]
struct CellRuntime {
    /// 当前负责该分片的 worker token；0 表示没有活跃任务。
    owner: u64,
    speed: f64,
    last_sample_bytes: i64,
    stalled_seconds: i64,
}

impl Cell {
    fn new(subworker: HttpSubworker) -> Self {
        Self {
            inner: Mutex::new(subworker),
            io: Mutex::new(()),
            runtime: Mutex::new(CellRuntime::default()),
        }
    }

    fn snapshot(&self) -> HttpSubworker {
        self.inner.lock().unwrap().clone()
    }

    fn position(&self) -> i64 {
        self.inner.lock().unwrap().position()
    }

    fn received(&self) -> i64 {
        self.inner.lock().unwrap().received_bytes
    }

    fn remaining(&self) -> i64 {
        self.inner.lock().unwrap().remaining()
    }

    fn is_owned_by(&self, token: u64) -> bool {
        self.runtime.lock().unwrap().owner == token
    }

    fn is_active(&self) -> bool {
        self.runtime.lock().unwrap().owner != 0
    }

    fn claim(&self, token: u64) {
        let _io = self.io.lock().unwrap();
        self.runtime.lock().unwrap().owner = token;
    }

    /// 接管：在 IO 锁内把归属切到新 worker，旧 worker 无法再提交写入。
    fn take_over(&self, token: u64) -> bool {
        let _io = self.io.lock().unwrap();
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.owner == 0 || runtime.owner == token {
            return false;
        }
        runtime.owner = token;
        runtime.speed = 0.0;
        runtime.stalled_seconds = 0;
        runtime.last_sample_bytes = self.inner.lock().unwrap().received_bytes;
        true
    }

    fn clear_owner(&self, token: u64) {
        let _io = self.io.lock().unwrap();
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.owner == token {
            runtime.owner = 0;
        }
    }

    /// 左侧并入/移除右侧分片时取消其挂起任务。
    fn cancel(&self) {
        let _io = self.io.lock().unwrap();
        self.runtime.lock().unwrap().owner = 0;
    }

    fn speed(&self) -> f64 {
        self.runtime.lock().unwrap().speed
    }

    fn stalled_seconds(&self) -> i64 {
        self.runtime.lock().unwrap().stalled_seconds
    }

    fn update_sample(&self, received: i64, remaining: i64, limited: bool) {
        let mut runtime = self.runtime.lock().unwrap();
        let delta = received - runtime.last_sample_bytes;
        runtime.last_sample_bytes = received;
        runtime.speed = if runtime.speed == 0.0 {
            delta as f64
        } else {
            (runtime.speed + delta as f64) / 2.0
        };
        runtime.stalled_seconds = if limited || delta > 0 || remaining == 0 {
            0
        } else {
            runtime.stalled_seconds + 1
        };
    }
}

static NEXT_WORKER_TOKEN: AtomicU64 = AtomicU64::new(1);

fn next_worker_token() -> u64 {
    NEXT_WORKER_TOKEN.fetch_add(1, Ordering::SeqCst)
}

enum Failure {
    Permanent(u16),
    RangeUnsupported,
    Task(TaskError),
    Io(std::io::Error),
    Cancelled,
}

impl Failure {
    fn detail(&self) -> String {
        match self {
            Self::Permanent(status) => format!("HTTP {status}"),
            Self::RangeUnsupported => "RangeNotSupported".to_string(),
            Self::Task(error) => error.to_string(),
            Self::Io(error) => error.to_string(),
            Self::Cancelled => "cancelled".to_string(),
        }
    }
}

fn is_fatal_io(error: &std::io::Error) -> bool {
    // errno: EIO=5, ENOSPC=28, EROFS=30, EDQUOT=122；Windows: ERROR_DISK_FULL=112,
    // ERROR_HANDLE_DISK_FULL=39, ERROR_DISK_QUOTA_EXCEEDED=129。
    matches!(
        error.raw_os_error(),
        Some(5) | Some(28) | Some(30) | Some(39) | Some(112) | Some(122) | Some(129)
    )
}

struct Ctx {
    url: Mutex<String>,
    headers: HashMap<String, String>,
    user_agent: String,
    client: Client,
    writer: GhostWriter,
    subs: Mutex<Vec<Arc<Cell>>>,
    file_size: AtomicI64,
    can_range: AtomicBool,
    range_confirmed: AtomicBool,
    finishing: Arc<AtomicBool>,
    abort: AtomicBool,
    accelerated: AtomicBool,
    speed_hist: Mutex<Vec<u64>>,
    accel_start: Mutex<Option<Instant>>,
    accel_workers: AtomicUsize,
    accel_speed: AtomicU64,
    total: AtomicU64,
    last_total: AtomicU64,
    speed: AtomicU64,
    failures: Mutex<Vec<Failure>>,
    active: AtomicUsize,
    handles: Mutex<Vec<JoinHandle<()>>>,
    hooks: RunHooks,
    offset: i64,
    is_range_step: bool,
    subworker_count: u16,
    max_reassign_size_kb: i64,
    record_path: PathBuf,
}

impl Ctx {
    fn snapshot(&self) -> Vec<HttpSubworker> {
        self.subs
            .lock()
            .unwrap()
            .iter()
            .map(|cell| cell.snapshot())
            .collect()
    }

    fn received(&self) -> i64 {
        self.subs
            .lock()
            .unwrap()
            .iter()
            .map(|cell| cell.received())
            .sum()
    }

    fn active_workers(&self) -> usize {
        self.subs
            .lock()
            .unwrap()
            .iter()
            .filter(|cell| cell.is_active())
            .count()
    }

    fn contains(&self, cell: &Arc<Cell>) -> bool {
        self.subs
            .lock()
            .unwrap()
            .iter()
            .any(|item| Arc::ptr_eq(item, cell))
    }

    fn empty_right_of(&self, cell: &Arc<Cell>) -> Option<Arc<Cell>> {
        let list = self.subs.lock().unwrap();
        let index = list.iter().position(|item| Arc::ptr_eq(item, cell))?;
        let right = list.get(index + 1)?;
        if right.received() == 0 {
            Some(right.clone())
        } else {
            None
        }
    }

    /// 上游 `_mergeRight`：右侧分片尚未收到任何数据时顺流并入，并立即取消
    /// 其挂起任务；循环直到覆盖到 `until` 或右侧已有进度。
    fn merge_right(&self, cell: &Arc<Cell>, until: i64) {
        loop {
            if cell.inner.lock().unwrap().end >= until {
                break;
            }
            let mut list = self.subs.lock().unwrap();
            let Some(index) = list.iter().position(|item| Arc::ptr_eq(item, cell)) else {
                break;
            };
            let Some(right) = list.get(index + 1).cloned() else {
                break;
            };
            if right.received() != 0 {
                break;
            }
            list.remove(index + 1);
            let right_end = right.snapshot().end;
            right.cancel();
            cell.inner.lock().unwrap().end = right_end;
        }
    }

    fn remove(&self, cell: &Arc<Cell>) {
        self.subs
            .lock()
            .unwrap()
            .retain(|item| !Arc::ptr_eq(item, cell));
    }

    fn request(&self, extra: &HashMap<String, String>) -> Result<Response, reqwest::Error> {
        let url = self.url.lock().unwrap().clone();
        let mut builder = self.client.get(&url);
        if !self.user_agent.is_empty() {
            builder = builder.header("user-agent", self.user_agent.clone());
        }
        for (key, value) in &self.headers {
            if key.eq_ignore_ascii_case("user-agent") {
                continue;
            }
            // 与上游 buildClient 一致：每次请求附带的 Accept-Encoding/Range 等
            // 会覆盖预设里的同名头（不区分大小写），避免发出重复请求头。
            if extra
                .keys()
                .any(|extra_key| extra_key.eq_ignore_ascii_case(key))
            {
                continue;
            }
            builder = builder.header(key, value);
        }
        for (key, value) in extra {
            builder = builder.header(key, value);
        }
        builder.send()
    }

    fn spawn(self: &Arc<Self>, cell: Arc<Cell>) {
        self.active.fetch_add(1, Ordering::SeqCst);
        let ctx = self.clone();
        let handle = thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let _guard = ActiveGuard(ctx.clone());
                let result = run_subworker(&ctx, &cell);
                if let Err(failure) = result {
                    if !matches!(failure, Failure::Cancelled) {
                        // 一个分片判定 Range 不可用/永久错误时，其余分片应立即收手，
                        // 否则它们会在 200 响应里无限重试，控制器永远等不到结束。
                        ctx.abort.store(true, Ordering::SeqCst);
                        ctx.failures.lock().unwrap().push(failure);
                    }
                }
            });
        if let Ok(handle) = handle {
            self.handles.lock().unwrap().push(handle);
        } else {
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.failures
                .lock()
                .unwrap()
                .push(Failure::Task(TaskError::new("无法创建下载线程")));
        }
    }
}

fn show_status(response: &Response) -> u16 {
    response.status().as_u16()
}

fn content_length(response: &Response) -> Option<i64> {
    response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
}

fn content_range(response: &Response) -> String {
    response
        .headers()
        .get("content-range")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

fn cloudflare(response: &Response) -> bool {
    let mut headers = HashMap::new();
    for key in response.headers().keys() {
        headers.insert(key.as_str().to_string(), String::new());
    }
    is_cloudflare_mitigated(&headers)
}

/// 分支 1：Range 模式但文件长度未知。
fn run_unknown_range(ctx: &Arc<Ctx>, cell: &Arc<Cell>) -> Result<(), Failure> {
    let mut bad_range = 0i32;
    loop {
        if ctx.abort.load(Ordering::SeqCst) {
            return Ok(());
        }
        if (ctx.hooks.cancelled)() || ctx.finishing.load(Ordering::SeqCst) {
            return Err(Failure::Cancelled);
        }
        let position = ctx.offset + cell.position();
        let mut headers = HashMap::new();
        headers.insert("range".to_string(), format!("bytes={position}-"));
        headers.insert("accept-encoding".to_string(), "identity".to_string());
        let response = match ctx.request(&headers) {
            Ok(response) => response,
            Err(error) => {
                if (ctx.hooks.cancelled)() {
                    return Err(Failure::Cancelled);
                }
                thread::sleep(RETRY_DELAY);
                let _ = error;
                continue;
            }
        };
        let status = show_status(&response);
        if is_permanent_status(status) || cloudflare(&response) {
            return Err(Failure::Permanent(status));
        }
        if status == 200 {
            if cell.received() == 0 {
                return Err(Failure::RangeUnsupported);
            }
            bad_range += 1;
            if bad_range >= MAX_BAD_RANGE_RESPONSES {
                return Err(Failure::Task(TaskError::new("服务器返回了异常的范围响应")));
            }
            thread::sleep(RETRY_DELAY);
            continue;
        }
        if status != 206 {
            thread::sleep(RETRY_DELAY);
            continue;
        }
        let mut buffer = vec![0u8; READ_BUFFER];
        let mut reader = TimeoutReader::new(response, STREAM_READ_TIMEOUT);
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if !ctx.contains(cell) {
                        return Ok(());
                    }
                    let write_at = cell.position();
                    if let Err(error) = ctx.writer.write(write_at, &buffer[..n]) {
                        return Err(if is_fatal_io(&error) {
                            Failure::Task(TaskError::new("磁盘空间不足"))
                        } else {
                            Failure::Io(error)
                        });
                    }
                    {
                        let mut inner = cell.inner.lock().unwrap();
                        inner.received_bytes += n as i64;
                    }
                    (ctx.hooks.report_speed)(n as u64);
                    (ctx.hooks.wait_speed_limit)();
                    if (ctx.hooks.cancelled)() || ctx.finishing.load(Ordering::SeqCst) {
                        return Err(Failure::Cancelled);
                    }
                }
                Err(error) => {
                    if (ctx.hooks.cancelled)() {
                        return Err(Failure::Cancelled);
                    }
                    let _ = error;
                    thread::sleep(RETRY_DELAY);
                    break;
                }
            }
        }
        ctx.writer.flush().map_err(Failure::Io)?;
        return Ok(());
    }
}

/// 分支 2：服务器不支持 Range，单流下载。
fn run_stream(ctx: &Arc<Ctx>, cell: &Arc<Cell>) -> Result<(), Failure> {
    loop {
        if ctx.abort.load(Ordering::SeqCst) {
            return Ok(());
        }
        if (ctx.hooks.cancelled)() && !ctx.finishing.load(Ordering::SeqCst) {
            return Err(Failure::Cancelled);
        }
        let response = match ctx.request(&HashMap::new()) {
            Ok(response) => response,
            Err(error) => {
                if ctx.finishing.load(Ordering::SeqCst) {
                    let received = cell.received();
                    ctx.writer.truncate(received).map_err(Failure::Io)?;
                    return Ok(());
                }
                let _ = error;
                thread::sleep(RETRY_DELAY);
                continue;
            }
        };
        let status = show_status(&response);
        if is_permanent_status(status) || cloudflare(&response) {
            return Err(Failure::Permanent(status));
        }
        if status != 200 {
            thread::sleep(RETRY_DELAY);
            continue;
        }
        ctx.writer.truncate(0).map_err(Failure::Io)?;
        {
            let mut inner = cell.inner.lock().unwrap();
            inner.received_bytes = 0;
        }
        let mut buffer = vec![0u8; READ_BUFFER];
        let mut reader = TimeoutReader::new(response, STREAM_READ_TIMEOUT);
        let mut interrupted: Option<String> = None;
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    let position = cell.position();
                    if let Err(error) = ctx.writer.write(position, &buffer[..n]) {
                        return Err(if is_fatal_io(&error) {
                            Failure::Task(TaskError::new("磁盘空间不足"))
                        } else {
                            Failure::Io(error)
                        });
                    }
                    {
                        let mut inner = cell.inner.lock().unwrap();
                        inner.received_bytes += n as i64;
                    }
                    (ctx.hooks.report_speed)(n as u64);
                    (ctx.hooks.wait_speed_limit)();
                    if (ctx.hooks.cancelled)() || ctx.finishing.load(Ordering::SeqCst) {
                        break;
                    }
                }
                Err(error) => {
                    interrupted = Some(error.to_string());
                    break;
                }
            }
        }
        let received = cell.received();
        ctx.writer.truncate(received).map_err(Failure::Io)?;
        if ctx.finishing.load(Ordering::SeqCst) || (ctx.hooks.cancelled)() {
            return Ok(());
        }
        if let Some(detail) = interrupted {
            if received > 0 {
                return Err(Failure::Task(
                    TaskError::new("连接已中断，已下载的内容已保留（{detail}）")
                        .with_param("detail", detail),
                ));
            }
            thread::sleep(RETRY_DELAY);
            continue;
        }
        return Ok(());
    }
}

/// 分支 3：Range 已知长度（含首次 200 响应确认长度并拆分）。
fn run_range(ctx: &Arc<Ctx>, cell: &Arc<Cell>, token: u64) -> Result<(), Failure> {
    let mut bad_range = 0i32;
    loop {
        if ctx.abort.load(Ordering::SeqCst) {
            return Ok(());
        }
        if (ctx.hooks.cancelled)() || ctx.finishing.load(Ordering::SeqCst) {
            return Err(Failure::Cancelled);
        }
        if !ctx.contains(cell) || !cell.is_owned_by(token) {
            return Ok(());
        }
        // 左侧分片已追平末尾：并入右侧还没收到数据的分片（并取消其任务）。
        ctx.merge_right(cell, cell.position());
        if cell.position() > cell.inner.lock().unwrap().end {
            return Ok(());
        }

        // 先取 cell 再取 subs，避免与 split_slowest 的 subs→cell 顺序形成死锁。
        let position = cell.position();
        let sole = !ctx.is_range_step && ctx.subs.lock().unwrap().len() == 1 && position == 0;
        let http_position = ctx.offset + position;
        let file_size = ctx.file_size.load(Ordering::SeqCst);
        let http_end = ctx.offset + file_size - 1;
        let mut headers = HashMap::new();
        headers.insert("accept-encoding".to_string(), "identity".to_string());
        if !sole {
            headers.insert(
                "range".to_string(),
                format!("bytes={http_position}-{http_end}"),
            );
        }

        let response = match ctx.request(&headers) {
            Ok(response) => response,
            Err(error) => {
                if (ctx.hooks.cancelled)() {
                    return Err(Failure::Cancelled);
                }
                if !ctx.contains(cell) || !cell.is_owned_by(token) {
                    return Ok(());
                }
                if cell.received() == 0 && !sole {
                    // 服务器限流时仅拒绝新连接，留待左侧分片并入。
                    let _ = error;
                    return Ok(());
                }
                thread::sleep(RETRY_DELAY);
                continue;
            }
        };
        // 请求在途时可能已被左侧并入或接管，先于状态码检查直接丢弃响应。
        if !ctx.contains(cell) || !cell.is_owned_by(token) {
            return Ok(());
        }
        let status = show_status(&response);
        if is_permanent_status(status) || cloudflare(&response) {
            return Err(Failure::Permanent(status));
        }

        if sole {
            // 首次整文件响应：确认 Content-Length 并拆分。
            if status != 200 {
                thread::sleep(RETRY_DELAY);
                continue;
            }
            if let Some(length) = content_length(&response) {
                ctx.file_size.store(length, Ordering::SeqCst);
                if length == 0 {
                    ctx.writer.truncate(0).map_err(Failure::Io)?;
                    return Ok(());
                }
                {
                    let mut inner = cell.inner.lock().unwrap();
                    inner.end = length - 1;
                }
                ctx.writer.truncate(length).map_err(Failure::Io)?;
            } else {
                // 缺少 Content-Length 时无法校验 Range，退化为单流。
                ctx.can_range.store(false, Ordering::SeqCst);
                ctx.file_size.store(UNKNOWN, Ordering::SeqCst);
                let mut inner = cell.inner.lock().unwrap();
                inner.end = i64::MAX;
            }
        } else {
            // 与上游一致：只有顶层 HttpTask 才校验总长度；rangeStep 子区间不知道远端总长度。
            let total = if ctx.is_range_step {
                None
            } else {
                Some(file_size)
            };
            let confirmed = status == 206
                && match_range(&content_range(&response), http_position, http_end, total);
            if status == 206 && confirmed {
                ctx.range_confirmed.store(true, Ordering::SeqCst);
            } else if status == 200 || status == 206 {
                let first_self = {
                    let list = ctx.subs.lock().unwrap();
                    list.len() == 1 && Arc::ptr_eq(&list[0], cell)
                };
                let any_received = ctx.received() > 0;
                if cell.received() == 0 && !first_self {
                    // 未收到数据的非首分片留待左侧并入。
                    return Ok(());
                }
                if ctx.range_confirmed.load(Ordering::SeqCst)
                    || ctx.offset > 0
                    || (status == 200 && any_received)
                {
                    bad_range += 1;
                    if bad_range >= MAX_BAD_RANGE_RESPONSES {
                        return Err(Failure::Task(TaskError::new("服务器返回了异常的范围响应")));
                    }
                    thread::sleep(RETRY_DELAY);
                    continue;
                }
                return Err(Failure::RangeUnsupported);
            } else {
                thread::sleep(RETRY_DELAY);
                continue;
            }
        }

        {
            let mut url = ctx.url.lock().unwrap();
            *url = response.url().to_string();
        }
        if sole && ctx.can_range.load(Ordering::SeqCst) {
            let added = split_slowest(ctx, ctx.subworker_count as usize);
            for new_cell in added {
                ctx.spawn(new_cell);
            }
        }

        let mut buffer = vec![0u8; READ_BUFFER];
        let mut reader = TimeoutReader::new(response, STREAM_READ_TIMEOUT);
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if !ctx.contains(cell) || !cell.is_owned_by(token) {
                        return Ok(());
                    }
                    // 数据块可能跨过当前末尾，先把右侧空分片并进来。
                    let target = cell.position() + n as i64;
                    ctx.merge_right(cell, target);
                    // 落盘与 receivedBytes 推进必须在 Cell.io 锁内完成，
                    // 确保被接管/并入的旧 worker 不能再提交进度。
                    let _io = cell.io.lock().unwrap();
                    if !cell.is_owned_by(token) {
                        return Ok(());
                    }
                    let (pos, ends) = {
                        let inner = cell.inner.lock().unwrap();
                        (inner.position(), inner.end)
                    };
                    // 长度未知时 end 可能是 i64::MAX，此时不限制单块长度。
                    let remaining = if ends == i64::MAX || ends == UNKNOWN {
                        n as i64
                    } else {
                        ends.saturating_sub(pos).saturating_add(1)
                    };
                    if remaining <= 0 {
                        break;
                    }
                    let take = (n as i64).min(remaining) as usize;
                    if let Err(error) = ctx.writer.write(pos, &buffer[..take]) {
                        return Err(if is_fatal_io(&error) {
                            Failure::Task(TaskError::new("磁盘空间不足"))
                        } else {
                            Failure::Io(error)
                        });
                    }
                    {
                        let mut inner = cell.inner.lock().unwrap();
                        inner.received_bytes += take as i64;
                    }
                    drop(_io);
                    (ctx.hooks.report_speed)(take as u64);
                    (ctx.hooks.wait_speed_limit)();
                    let done = {
                        let inner = cell.inner.lock().unwrap();
                        inner.position() > inner.end
                    };
                    if done || ctx.finishing.load(Ordering::SeqCst) || (ctx.hooks.cancelled)() {
                        break;
                    }
                }
                Err(_) => {
                    if (ctx.hooks.cancelled)() {
                        return Err(Failure::Cancelled);
                    }
                    thread::sleep(RETRY_DELAY);
                    break;
                }
            }
        }

        if !ctx.can_range.load(Ordering::SeqCst) {
            let position = cell.position();
            ctx.writer.truncate(position).map_err(Failure::Io)?;
            return Ok(());
        }
        let _io = cell.io.lock().unwrap();
        if !cell.is_owned_by(token) {
            return Ok(());
        }
        let done = {
            let mut inner = cell.inner.lock().unwrap();
            if inner.position() > inner.end {
                inner.received_bytes = inner.end - inner.start + 1;
                true
            } else {
                false
            }
        };
        drop(_io);
        if done {
            // 外层 worker 循环会调用 `_reassignSubworker` 接着下新分片/接管 victim。
            return Ok(());
        }
        // 响应提前收尾但分片还没下完：继续外层重试。
    }
}

fn run_subworker(ctx: &Arc<Ctx>, cell: &Arc<Cell>) -> Result<(), Failure> {
    if ctx.can_range.load(Ordering::SeqCst) && ctx.file_size.load(Ordering::SeqCst) == UNKNOWN {
        run_unknown_range(ctx, cell)
    } else if !ctx.can_range.load(Ordering::SeqCst) {
        run_stream(ctx, cell)
    } else {
        // 上游 `_runSubworker` 的 Range 分支：一个 worker 完成当前分片后
        // 先拆最慢分片或接管停滞 victim，再继续下载下一个分片。
        let token = next_worker_token();
        let mut current = Some(cell.clone());
        let mut caller_speed = 0.0f64;
        while let Some(cell) = current {
            if !ctx.contains(&cell) {
                break;
            }
            cell.claim(token);
            let initial = cell.received();
            let result = run_range(ctx, &cell, token);
            let still_owned = cell.is_owned_by(token);
            if still_owned {
                cell.clear_owner(token);
            }
            if !still_owned {
                // 被并入或原 worker 已失去分片归属：本 worker 静默退出。
                return Ok(());
            }
            result?;
            if !ctx.contains(&cell) {
                break;
            }
            if cell.received() > initial {
                let speed = cell.speed();
                let delta = (cell.received() - initial) as f64;
                caller_speed = if speed > 0.0 {
                    speed
                } else {
                    caller_speed.max(delta)
                };
            }
            current = reassign_subworker(ctx, token, caller_speed);
        }
        Ok(())
    }
}

/// `_splitSlowest`
fn split_slowest(ctx: &Arc<Ctx>, count: usize) -> Vec<Arc<Cell>> {
    split_slowest_with_min(ctx, count, 2)
}

/// 上游 4.7.3 `_splitSlowest(count, minSize)`：只从剩余量不少于 minSize 的
/// 分片里挑最慢者（停滞优先，其次剩余/速度，最后剩余量）。
fn split_slowest_with_min(ctx: &Arc<Ctx>, count: usize, min_size: i64) -> Vec<Arc<Cell>> {
    let mut list = ctx.subs.lock().unwrap();
    let mut slowest_index: Option<usize> = None;
    let mut slowest_key: (bool, f64, i64) = (false, 0.0, 0);
    for (index, cell) in list.iter().enumerate() {
        let inner = cell.inner.lock().unwrap();
        let remaining = inner.remaining();
        // 未知长度单流用 `i64::MAX` 表示无上限；上游该分片 end=0、remaining=0，
        // 不参与拆片。
        if inner.end == i64::MAX || remaining < min_size {
            continue;
        }
        drop(inner);
        let speed = cell.speed();
        let key = (
            cell.stalled_seconds() >= 2,
            if speed > 0.0 {
                remaining as f64 / speed
            } else {
                0.0
            },
            remaining,
        );
        let better = slowest_index.is_none()
            || key.0 > slowest_key.0
            || (key.0 == slowest_key.0
                && (key.1.total_cmp(&slowest_key.1) == std::cmp::Ordering::Greater
                    || (key.1.total_cmp(&slowest_key.1) == std::cmp::Ordering::Equal
                        && key.2 > slowest_key.2)));
        if better {
            slowest_index = Some(index);
            slowest_key = key;
        }
    }
    let Some(slowest_index) = slowest_index else {
        return Vec::new();
    };
    let remaining = list[slowest_index].remaining();
    let count = (count as i64).min(remaining).max(0) as usize;
    if count < 2 {
        return Vec::new();
    }
    let base = remaining / count as i64;
    let remainder = remaining % count as i64;
    let (position, old_end) = {
        let inner = list[slowest_index].inner.lock().unwrap();
        (inner.position(), inner.end)
    };
    let first_end = position + base + remainder - 1;
    {
        let mut inner = list[slowest_index].inner.lock().unwrap();
        inner.end = first_end;
    }
    let mut created = Vec::new();
    let mut start = first_end + 1;
    for index in 0..count - 1 {
        let end = if index == count - 2 {
            old_end
        } else {
            start + base - 1
        };
        let cell = Arc::new(Cell::new(HttpSubworker::new(
            list.len() + index,
            start,
            end,
        )));
        created.push(cell);
        start += base;
    }
    let insert_at = slowest_index + 1;
    for (offset, cell) in created.iter().enumerate() {
        list.insert(insert_at + offset, cell.clone());
    }
    created
}

/// 上游 4.7.3 `_reassignSubworker`：分片剩余足够大时先拆最慢分片并把新分片
/// 交给当前 worker 接着下；否则在未限速时从停滞/过慢分片中挑选 victim 接管。
fn reassign_subworker(
    ctx: &Arc<Ctx>,
    token: u64,
    caller_speed: f64,
) -> Option<Arc<Cell>> {
    if ctx.file_size.load(Ordering::SeqCst) <= 0 {
        return None;
    }
    let min_size = ctx.max_reassign_size_kb * 1024;
    let split = split_slowest_with_min(ctx, 2, min_size);
    if let Some(cell) = split.into_iter().next() {
        return Some(cell);
    }
    // 上游 `cfg.isSpeedLimitEnabled`：限速时速度不能代表链路能力，不接管。
    if crate::engines::ghost::current_general_config().speed_limit_enabled || caller_speed <= 0.0 {
        return None;
    }
    const STALL_TAKEOVER_SECONDS: i64 = 5;
    let mut candidates: Vec<Arc<Cell>> = Vec::new();
    {
        let list = ctx.subs.lock().unwrap();
        for cell in list.iter() {
            let remaining = cell.remaining();
            if remaining <= 0 || !cell.is_active() {
                continue;
            }
            let stalled = cell.stalled_seconds();
            let speed = cell.speed();
            if stalled >= STALL_TAKEOVER_SECONDS
                || (speed > 0.0
                    && (remaining as f64 / speed) >= STALL_TAKEOVER_SECONDS as f64
                    && caller_speed >= speed * 4.0)
            {
                candidates.push(cell.clone());
            }
        }
    }
    // 上游 max key=(stalledSeconds, remaining / max(speed, 1.0))，并列取先者。
    let mut victim: Option<(Arc<Cell>, i64, f64)> = None;
    for cell in candidates {
        let remaining = cell.remaining() as f64;
        let stalled = cell.stalled_seconds();
        let score = remaining / cell.speed().max(1.0);
        let better = match &victim {
            None => true,
            Some((_, best_stalled, best_score)) => {
                stalled > *best_stalled
                    || (stalled == *best_stalled
                        && score.total_cmp(best_score) == std::cmp::Ordering::Greater)
            }
        };
        if better {
            victim = Some((cell, stalled, score));
        }
    }
    let (cell, _, _) = victim?;
    if cell.take_over(token) {
        Some(cell)
    } else {
        None
    }
}

/// `_autoSpeedUp`
fn auto_speed_up(ctx: &Arc<Ctx>) {
    if ctx.accelerated.load(Ordering::SeqCst) || !ctx.hooks.auto_speed_up {
        return;
    }
    let speed = ctx.speed.load(Ordering::SeqCst);
    {
        let mut history = ctx.speed_hist.lock().unwrap();
        history.push(speed);
        if history.len() > 5 {
            history.remove(0);
        }
        if history.len() < 5 {
            return;
        }
    }
    let history = ctx.speed_hist.lock().unwrap().clone();
    let avg = history.iter().sum::<u64>() as f64 / history.len() as f64;
    if avg == 0.0 {
        return;
    }
    let deviation = history
        .iter()
        .map(|value| ((*value as f64 - avg) / avg).abs())
        .fold(0.0f64, f64::max);
    if deviation > 0.15 {
        return;
    }

    let mut start = ctx.accel_start.lock().unwrap();
    match *start {
        None => {
            let workers = ctx.active_workers();
            if workers == 0 {
                return;
            }
            ctx.accel_workers.store(workers, Ordering::SeqCst);
            ctx.accel_speed.store(avg.round() as u64, Ordering::SeqCst);
            *start = Some(Instant::now());
            drop(start);
            let min_size = ctx.max_reassign_size_kb * 1024;
            for _ in 0..4 {
                if let Some(new_cell) = split_slowest_with_min(ctx, 2, min_size).into_iter().next()
                {
                    ctx.spawn(new_cell);
                }
            }
        }
        Some(at) => {
            if at.elapsed() <= Duration::from_secs(5) {
                return;
            }
            let initial_workers = ctx.accel_workers.load(Ordering::SeqCst) as f64;
            if initial_workers <= 0.0 {
                *start = None;
                return;
            }
            let current_workers = ctx.active_workers() as f64;
            let initial_speed = ctx.accel_speed.load(Ordering::SeqCst).max(1) as f64;
            let worker_ratio = (current_workers - initial_workers) / initial_workers;
            let speed_ratio = (avg - initial_speed) / initial_speed;
            if worker_ratio <= 0.0 || speed_ratio < 0.8 * worker_ratio {
                ctx.accelerated.store(true, Ordering::SeqCst);
            }
            // 加速有效或无效都重置检查点，下一轮重新评估（与上游一致）。
            *start = None;
        }
    }
}

/// `_supervise`：每秒写 `.ghd`、算速度与进度、触发自动加速。
fn start_supervise(ctx: Arc<Ctx>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut record = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&ctx.record_path)
                .ok();
            // 上游 `_supervise` 开始前把 lastSampleBytes 对齐到当前进度。
            for cell in ctx.subs.lock().unwrap().iter() {
                let received = cell.received();
                cell.runtime.lock().unwrap().last_sample_bytes = received;
            }
            loop {
                if stop.load(Ordering::SeqCst) || ctx.finishing.load(Ordering::SeqCst) {
                    break;
                }
                if ctx.can_range.load(Ordering::SeqCst) {
                    if let Some(file) = record.as_mut() {
                        let snapshot = ctx.snapshot();
                        let mut bytes = Vec::with_capacity(snapshot.len() * 24);
                        for item in &snapshot {
                            bytes.extend_from_slice(&(item.start as u64).to_le_bytes());
                            bytes.extend_from_slice(&(item.position() as u64).to_le_bytes());
                            bytes.extend_from_slice(&(item.end as u64).to_le_bytes());
                        }
                        let _ = ctx.writer.flush();
                        let _ = file.seek(SeekFrom::Start(0));
                        let _ = file.write_all(&bytes);
                        let _ = file.set_len(bytes.len() as u64);
                        let _ = file.flush();
                    }
                }
                // 上游逐分片采样：speed 为滑动平均，停滞秒数仅在不限速、
                // 本秒无进展且分片未完成时累计。
                let limited = crate::engines::ghost::current_general_config().speed_limit_enabled;
                let cells = ctx.subs.lock().unwrap().clone();
                for cell in cells {
                    let (received, remaining) = {
                        let inner = cell.inner.lock().unwrap();
                        (inner.received_bytes, inner.remaining())
                    };
                    cell.update_sample(received, remaining, limited);
                }
                let received = ctx.received().max(0) as u64;
                let last = ctx.last_total.swap(received, Ordering::SeqCst);
                let speed = received.saturating_sub(last);
                ctx.total.store(received, Ordering::SeqCst);
                ctx.speed.store(speed, Ordering::SeqCst);
                let file_size = ctx.file_size.load(Ordering::SeqCst);
                let progress = if file_size > 0 {
                    (received as f64 / file_size as f64 * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                (ctx.hooks.progress)(received, speed, progress);
                auto_speed_up(&ctx);
                thread::sleep(Duration::from_secs(1));
            }
            let _ = ctx.writer.flush();
        })
        .expect("supervise thread")
}

/// 对应上游 `HttpTaskStep.run` finally 分支：开启 `shouldPreserveLastModified`
/// 且响应带 Last-Modified 时，把文件修改时间回写为服务器时间。
fn apply_preserved_last_modified(path: &std::path::Path, last_modified: &str) {
    if !crate::engines::ghost::current_general_config().preserve_last_modified {
        return;
    }
    apply_last_modified_time(path, last_modified);
}

fn apply_last_modified_time(path: &std::path::Path, last_modified: &str) {
    if last_modified.trim().is_empty() {
        return;
    }
    let Ok(time) = httpdate::parse_http_date(last_modified) else {
        return;
    };
    let modified = filetime::FileTime::from_system_time(time);
    let _ = filetime::set_file_times(path, modified, modified);
}

impl HttpTaskStep {
    /// 对应上游 `HttpTaskStep.run()`。返回 `Completed` 表示正常结束，
    /// `Cancelled` 表示被暂停/取消，断点已落盘。
    pub fn run(&mut self, hooks: RunHooks) -> Result<RunOutcome, TaskError> {
        self.is_finishing = false;
        self.finish_flag.store(false, Ordering::SeqCst);
        let mut subworkers = if self.can_use_range_requests {
            self.load_record()
        } else {
            Vec::new()
        };
        let mut is_resuming = !subworkers.is_empty();
        if !is_resuming {
            self.delete_record();
            subworkers = self.build_subworkers();
        }
        self.subworkers = subworkers;

        let client = crate::engines::ghost::configure_ghost_client(Client::builder())
            .connect_timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .map_err(|error| {
                TaskError::new("创建 HTTP 客户端失败：{detail}").with_param("detail", error)
            })?;

        loop {
            let (client_headers, client_user_agent) = self.client_identity();
            let path = self.output_path();
            let writer = GhostWriter::open(&path).map_err(|error| {
                TaskError::new("无法打开下载文件：{detail}").with_param("detail", error)
            })?;
            if !is_resuming && self.file_size > 0 {
                let _ = writer.truncate(self.file_size);
            }
            if is_resuming {
                // 续传时保持已有内容，仅补齐预分配长度。
                let _ = writer.truncate(self.file_size);
            }

            let cells: Vec<Arc<Cell>> = self
                .subworkers
                .iter()
                .cloned()
                .map(|item| Arc::new(Cell::new(item)))
                .collect();

            let ctx = Arc::new(Ctx {
                url: Mutex::new(self.url.clone()),
                headers: client_headers,
                user_agent: client_user_agent,
                client: client.clone(),
                writer,
                subs: Mutex::new(cells.clone()),
                file_size: AtomicI64::new(self.file_size),
                can_range: AtomicBool::new(self.can_use_range_requests),
                range_confirmed: AtomicBool::new(false),
                finishing: self.finish_flag.clone(),
                abort: AtomicBool::new(false),
                accelerated: AtomicBool::new(self.is_accelerated),
                speed_hist: Mutex::new(Vec::new()),
                accel_start: Mutex::new(None),
                accel_workers: AtomicUsize::new(cells.len()),
                accel_speed: AtomicU64::new(0),
                total: AtomicU64::new(0),
                last_total: AtomicU64::new(0),
                speed: AtomicU64::new(0),
                failures: Mutex::new(Vec::new()),
                active: AtomicUsize::new(0),
                handles: Mutex::new(Vec::new()),
                hooks: hooks.clone(),
                offset: self.http_byte_offset,
                is_range_step: self.is_range_step,
                subworker_count: self.subworker_count,
                max_reassign_size_kb: crate::engines::ghost::current_general_config()
                    .max_reassign_size,
                record_path: self.record_path(),
            });

            // 上游 run()：续传时按 subworkerCount 把剩余最大的分片再拆分，
            // 让并发数尽快回到配置值；新分片与已有分片一起启动。
            if is_resuming {
                let existing = ctx.subs.lock().unwrap().len() as i64;
                let count = self.subworker_count as i64 - existing + 1;
                if count >= 2 {
                    split_slowest(&ctx, count as usize);
                }
            }
            let stop = Arc::new(AtomicBool::new(false));
            let supervisor = start_supervise(ctx.clone(), stop.clone());
            let to_spawn = ctx.subs.lock().unwrap().clone();
            for cell in to_spawn {
                ctx.spawn(cell);
            }
            while ctx.active.load(Ordering::SeqCst) > 0 {
                thread::sleep(Duration::from_millis(50));
            }
            stop.store(true, Ordering::SeqCst);
            let _ = supervisor.join();
            {
                let mut handles = ctx.handles.lock().unwrap();
                for handle in handles.drain(..) {
                    let _ = handle.join();
                }
            }

            let failures = std::mem::take(&mut *ctx.failures.lock().unwrap());
            let cancelled = (ctx.hooks.cancelled)()
                || failures
                    .iter()
                    .any(|failure| matches!(failure, Failure::Cancelled));

            // 同步运行态回模型层。
            self.subworkers = ctx.snapshot();
            self.file_size = ctx.file_size.load(Ordering::SeqCst);
            self.can_use_range_requests = ctx.can_range.load(Ordering::SeqCst);
            self.is_accelerated = ctx.accelerated.load(Ordering::SeqCst);
            self.base.received_bytes = ctx.total.load(Ordering::SeqCst);
            self.base.speed = 0;

            if cancelled {
                if self.can_use_range_requests {
                    let _ = self.save_record();
                }
                self.base.status = TaskStatus::Paused;
                return Ok(RunOutcome::Cancelled);
            }

            if failures.is_empty() {
                self.delete_record();
                let _ = ctx.writer.flush();
                apply_preserved_last_modified(&path, &self.last_modified);
                self.base.progress = 100.0;
                if self.file_size > 0 {
                    self.base.received_bytes = self.file_size as u64;
                }
                self.base.status = TaskStatus::Completed;
                return Ok(RunOutcome::Completed);
            }

            let has_range_unsupported = failures
                .iter()
                .any(|failure| matches!(failure, Failure::RangeUnsupported));
            if has_range_unsupported {
                if is_resuming {
                    is_resuming = false;
                } else {
                    self.can_use_range_requests = false;
                }
                self.subworkers = self.build_subworkers();
                self.delete_record();
                self.file_size = if self.can_use_range_requests {
                    self.file_size
                } else {
                    UNKNOWN
                };
                if !self.can_use_range_requests {
                    // 单流模式不需要预分配长度。
                    self.file_size = UNKNOWN;
                }
                continue;
            }

            if let Some(Failure::Permanent(status)) = failures
                .iter()
                .find(|failure| matches!(failure, Failure::Permanent(_)))
            {
                self.delete_record();
                return Err(
                    TaskError::new("服务器返回了错误（{status}）").with_param("status", status)
                );
            }
            if let Some(Failure::Task(error)) = failures
                .iter()
                .find(|failure| matches!(failure, Failure::Task(_)))
            {
                if self.can_use_range_requests {
                    let _ = self.save_record();
                }
                return Err(error.clone());
            }
            if let Some(Failure::Io(error)) = failures
                .iter()
                .find(|failure| matches!(failure, Failure::Io(_)))
            {
                let fatal = is_fatal_io(&error);
                self.delete_record();
                return Err(if fatal {
                    TaskError::new("磁盘空间不足")
                } else {
                    TaskError::new("写入文件失败（{detail}）").with_param("detail", error)
                });
            }

            let detail = failures
                .iter()
                .map(|failure| failure.detail())
                .collect::<Vec<_>>()
                .join("; ");
            self.delete_record();
            return Err(TaskError::new("下载失败（{detail}）").with_param("detail", detail));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_covers_range_and_records_positions() {
        let dir = std::env::temp_dir().join(format!("qwget-ghost-runner-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut step = HttpTaskStep::new(0);
        step.file_path = dir.join("split.bin").to_string_lossy().to_string();
        step.can_use_range_requests = true;
        step.file_size = 1000;
        step.subworkers = vec![HttpSubworker::new(0, 0, 999)];
        let hooks = RunHooks::default();
        // 只验证拆分不产生空洞，不启动真实网络。
        let _ = hooks;
        let list = Mutex::new(vec![Arc::new(Cell::new(HttpSubworker::new(0, 0, 999)))]);
        let ctx = Ctx {
            url: Mutex::new(String::new()),
            headers: HashMap::new(),
            user_agent: String::new(),
            client: Client::new(),
            writer: GhostWriter::open(&dir.join("split.bin")).unwrap(),
            subs: list,
            file_size: AtomicI64::new(1000),
            can_range: AtomicBool::new(true),
            range_confirmed: AtomicBool::new(false),
            finishing: Arc::new(AtomicBool::new(false)),
            abort: AtomicBool::new(false),
            accelerated: AtomicBool::new(false),
            speed_hist: Mutex::new(Vec::new()),
            accel_start: Mutex::new(None),
            accel_workers: AtomicUsize::new(1),
            accel_speed: AtomicU64::new(0),
            total: AtomicU64::new(0),
            last_total: AtomicU64::new(0),
            speed: AtomicU64::new(0),
            failures: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            handles: Mutex::new(Vec::new()),
            hooks: RunHooks::default(),
            offset: 0,
            is_range_step: false,
            subworker_count: 8,
            max_reassign_size_kb: 512,
            record_path: dir.join("split.bin.ghd"),
        };
        let ctx = Arc::new(ctx);
        let added = split_slowest(&ctx, 3);
        assert_eq!(added.len(), 2);
        let snapshot = ctx.snapshot();
        assert_eq!(snapshot[0].start, 0);
        assert_eq!(snapshot.last().unwrap().end, 999);
        for pair in snapshot.windows(2) {
            assert_eq!(pair[0].end + 1, pair[1].start);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct SlowReader {
        data: Vec<u8>,
        position: usize,
    }

    impl std::io::Read for SlowReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let take = buffer
                .len()
                .min(4 * 1024)
                .min(self.data.len().saturating_sub(self.position));
            if take == 0 {
                return Ok(0);
            }
            thread::sleep(Duration::from_millis(5));
            buffer[..take].copy_from_slice(&self.data[self.position..self.position + take]);
            self.position += take;
            Ok(take)
        }
    }

    fn parse_range(value: &str) -> Option<(usize, usize)> {
        let spec = value.trim().strip_prefix("bytes=")?;
        let (start, end) = spec.split_once('-')?;
        let start = start.parse::<usize>().ok()?;
        let end = if end.is_empty() {
            usize::MAX
        } else {
            end.parse::<usize>().ok()?
        };
        Some((start, end))
    }

    #[test]
    fn end_to_end_range_download_writes_the_whole_file() {
        use tiny_http::{Header, Response, Server};

        let total: usize = 256 * 1024;
        let data: Vec<u8> = (0..total).map(|index| (index % 251) as u8).collect();
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = stop.clone();
        let ranged = Arc::new(AtomicUsize::new(0));
        let ranged_server = ranged.clone();
        let payload = Arc::new(data.clone());
        let handle = thread::spawn(move || {
            while !stop_server.load(Ordering::SeqCst) {
                let request = match server.recv_timeout(Duration::from_millis(200)) {
                    Ok(Some(request)) => request,
                    _ => continue,
                };
                let payload = payload.clone();
                let ranged_server = ranged_server.clone();
                // 每个请求独立线程，避免单个整文件响应阻塞后续 Range 请求。
                let _ = thread::spawn(move || {
                    let range = request
                        .headers()
                        .iter()
                        .find(|header| header.field.equiv("Range"))
                        .map(|header| header.value.as_str().to_string());
                    if range.is_some() {
                        ranged_server.fetch_add(1, Ordering::SeqCst);
                    }
                    let (start, end) = match range.as_deref().and_then(parse_range) {
                        Some((start, end)) => (start, end.min(total - 1)),
                        None => (0, total - 1),
                    };
                    if range.is_none() {
                        // 首次整文件响应放慢，给拆分出的 Range 分片留出请求窗口。
                        let reader: Box<dyn std::io::Read + Send> = Box::new(SlowReader {
                            data: payload[start..=end].to_vec(),
                            position: 0,
                        });
                        let length = end - start + 1;
                        let mut response = Response::new(
                            tiny_http::StatusCode(200),
                            Vec::new(),
                            reader,
                            Some(length),
                            None,
                        )
                        .with_chunked_threshold(8 * 1024 * 1024);
                        response.add_header(Header::from_bytes("Accept-Ranges", "bytes").unwrap());
                        response.add_header(
                            Header::from_bytes("Content-Length", length.to_string()).unwrap(),
                        );
                        let _ = request.respond(response);
                        return;
                    }
                    let body = payload[start..=end].to_vec();
                    let length = body.len();
                    let mut response =
                        Response::from_data(body).with_chunked_threshold(8 * 1024 * 1024);
                    response = response.with_status_code(tiny_http::StatusCode(206));
                    response.add_header(
                        Header::from_bytes(
                            "Content-Range",
                            format!("bytes {}-{}/{}", start, end, total),
                        )
                        .unwrap(),
                    );
                    response.add_header(Header::from_bytes("Accept-Ranges", "bytes").unwrap());
                    response.add_header(
                        Header::from_bytes("Content-Length", length.to_string()).unwrap(),
                    );
                    let _ = request.respond(response);
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("qwget-ghost-e2e-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("e2e.bin");
        let mut step = HttpTaskStep::new(0);
        step.url = format!("http://{addr}/e2e.bin");
        step.file_path = path.to_string_lossy().to_string();
        step.file_size = total as i64;
        step.can_use_range_requests = true;
        step.subworker_count = 4;

        let outcome = step.run(RunHooks::default()).unwrap();
        assert_eq!(outcome, RunOutcome::Completed);
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert!(!step.record_path().exists());
        assert!(
            ranged.load(Ordering::SeqCst) > 0,
            "应当走 Range 分段路径，而不是单流兜底"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_ignoring_server_still_completes_without_corruption() {
        use tiny_http::{Header, Response, Server};

        let total: usize = 128 * 1024;
        let data: Vec<u8> = (0..total).map(|index| (index % 239) as u8).collect();
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = stop.clone();
        let payload = Arc::new(data.clone());
        let handle = thread::spawn(move || {
            while !stop_server.load(Ordering::SeqCst) {
                let request = match server.recv_timeout(Duration::from_millis(200)) {
                    Ok(Some(request)) => request,
                    _ => continue,
                };
                let payload = payload.clone();
                let _ = thread::spawn(move || {
                    // 故意忽略 Range，总是 200 全量响应，验证降级单流。
                    let mut response = Response::from_data(payload.to_vec())
                        .with_chunked_threshold(8 * 1024 * 1024);
                    response.add_header(Header::from_bytes("Accept-Ranges", "none").unwrap());
                    response.add_header(
                        Header::from_bytes("Content-Length", total.to_string()).unwrap(),
                    );
                    let _ = request.respond(response);
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("qwget-ghost-fallback-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("fallback.bin");
        let mut step = HttpTaskStep::new(0);
        step.url = format!("http://{addr}/fallback.bin");
        step.file_path = path.to_string_lossy().to_string();
        step.file_size = total as i64;
        step.can_use_range_requests = true;
        step.subworker_count = 3;

        let outcome = step.run(RunHooks::default()).unwrap();
        assert_eq!(outcome, RunOutcome::Completed);
        assert_eq!(std::fs::read(&path).unwrap(), data);

        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserved_last_modified_sets_file_mtime() {
        let dir = std::env::temp_dir().join(format!("qwget-ghost-mtime-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("mtime.bin");
        std::fs::write(&path, b"hello").unwrap();
        // 上游 finally 用 httpdate 解析后 os.utime 回写；非法/空值忽略。
        apply_last_modified_time(&path, "Wed, 21 Oct 2015 07:28:00 GMT");
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let expected = httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap();
        assert_eq!(
            mtime
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            expected
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        );
        apply_last_modified_time(&path, "not-a-date");
        let unchanged = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            unchanged
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            expected
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
