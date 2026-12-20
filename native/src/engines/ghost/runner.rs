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
}

impl Cell {
    fn new(subworker: HttpSubworker) -> Self {
        Self {
            inner: Mutex::new(subworker),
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
fn run_range(ctx: &Arc<Ctx>, cell: &Arc<Cell>) -> Result<(), Failure> {
    let mut bad_range = 0i32;
    loop {
        if ctx.abort.load(Ordering::SeqCst) {
            return Ok(());
        }
        if (ctx.hooks.cancelled)() || ctx.finishing.load(Ordering::SeqCst) {
            return Err(Failure::Cancelled);
        }
        if !ctx.contains(cell) {
            return Ok(());
        }
        // 左侧分片已追平末尾：并入右侧还没收到数据的分片。
        loop {
            let needs_merge = {
                let inner = cell.inner.lock().unwrap();
                inner.end < inner.position()
            };
            if !needs_merge {
                break;
            }
            let Some(right) = ctx.empty_right_of(cell) else {
                break;
            };
            let right_end = right.snapshot().end;
            {
                let mut inner = cell.inner.lock().unwrap();
                inner.end = right_end;
            }
            ctx.remove(&right);
        }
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

        let mut response = match ctx.request(&headers) {
            Ok(response) => response,
            Err(error) => {
                if (ctx.hooks.cancelled)() {
                    return Err(Failure::Cancelled);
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
        if !ctx.contains(cell) {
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
                let first_self = !ctx.contains(cell)
                    || ctx
                        .subs
                        .lock()
                        .unwrap()
                        .first()
                        .map(|item| Arc::ptr_eq(item, cell))
                        .unwrap_or(false);
                let any_received = ctx.received() > 0;
                if cell.received() == 0 && !first_self {
                    thread::sleep(RETRY_DELAY);
                    continue;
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
                    if !ctx.contains(cell) {
                        return Ok(());
                    }
                    // 数据块可能跨过当前末尾，先把右侧空分片并进来。
                    loop {
                        let (pos, ends) = {
                            let inner = cell.inner.lock().unwrap();
                            (inner.position(), inner.end)
                        };
                        if ends >= pos + n as i64 {
                            break;
                        }
                        let Some(right) = ctx.empty_right_of(cell) else {
                            break;
                        };
                        let right_end = right.snapshot().end;
                        {
                            let mut inner = cell.inner.lock().unwrap();
                            inner.end = right_end;
                        }
                        ctx.remove(&right);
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
                    let write_at = pos;
                    if let Err(error) = ctx.writer.write(write_at, &buffer[..take]) {
                        return Err(if is_fatal_io(&error) {
                            Failure::Task(TaskError::new("磁盘空间不足"))
                        } else {
                            Failure::Io(error)
                        });
                    }
                    if !ctx.contains(cell) {
                        return Ok(());
                    }
                    {
                        let mut inner = cell.inner.lock().unwrap();
                        inner.received_bytes += take as i64;
                    }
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
        let done = {
            let mut inner = cell.inner.lock().unwrap();
            if inner.position() > inner.end {
                inner.received_bytes = inner.end - inner.start + 1;
                true
            } else {
                false
            }
        };
        if done {
            reassign(ctx);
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
        run_range(ctx, cell)
    }
}

/// `_splitSlowest`
fn split_slowest(ctx: &Arc<Ctx>, count: usize) -> Vec<Arc<Cell>> {
    let mut list = ctx.subs.lock().unwrap();
    let slowest_index = match list
        .iter()
        .enumerate()
        .max_by_key(|(_, cell)| {
            let inner = cell.inner.lock().unwrap();
            (inner.end - inner.position() + 1).max(0)
        })
        .map(|(index, _)| index)
    {
        Some(index) => index,
        None => return Vec::new(),
    };
    let remaining = {
        let inner = list[slowest_index].inner.lock().unwrap();
        (inner.end - inner.position() + 1).max(0)
    };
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

/// `_reassignSubworker`
fn reassign(ctx: &Arc<Ctx>) {
    if ctx.file_size.load(Ordering::SeqCst) <= 0 {
        return;
    }
    let slowest_remaining = {
        let list = ctx.subs.lock().unwrap();
        list.iter()
            .map(|cell| {
                let inner = cell.inner.lock().unwrap();
                (inner.end - inner.position() + 1).max(0)
            })
            .max()
            .unwrap_or(0)
    };
    if slowest_remaining < ctx.max_reassign_size_kb * 1024 {
        return;
    }
    for cell in split_slowest(ctx, 2) {
        ctx.spawn(cell);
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
            let workers = ctx.subs.lock().unwrap().len();
            ctx.accel_workers.store(workers, Ordering::SeqCst);
            ctx.accel_speed.store(avg as u64, Ordering::SeqCst);
            *start = Some(Instant::now());
            drop(start);
            for _ in 0..4 {
                reassign(ctx);
            }
        }
        Some(at) => {
            if at.elapsed() <= Duration::from_secs(5) {
                return;
            }
            let initial_workers = ctx.accel_workers.load(Ordering::SeqCst).max(1) as f64;
            let current_workers = ctx.subs.lock().unwrap().len() as f64;
            let initial_speed = ctx.accel_speed.load(Ordering::SeqCst).max(1) as f64;
            let worker_ratio = (current_workers - initial_workers) / initial_workers;
            let speed_ratio = (avg - initial_speed) / initial_speed;
            if worker_ratio <= 0.0 || speed_ratio < 0.8 * worker_ratio {
                ctx.accelerated.store(true, Ordering::SeqCst);
                *start = None;
            } else {
                *start = None;
            }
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

            let stop = Arc::new(AtomicBool::new(false));
            let supervisor = start_supervise(ctx.clone(), stop.clone());
            for cell in cells {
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
