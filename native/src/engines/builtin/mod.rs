//! A 引擎「QW 内置引擎」：集合各上游引擎的长处。
//!
//! 版权归属：
//! - 分段窃取/动态接续思路参考 Ghost Downloader 3（GPL-3.0）；
//! - Range/If-Range 校验、206 内容范围校验、单流降级参考 Gopeed（GPL-3.0）；
//! - 预分配与 `.state` 断点思路参考 XDM（xdm-core）；
//! - 重试退避、Retry-After、并发分片校验参考 AB Download Manager / JDownloader 2；
//! - 协议路由把 BT/种子/磁力/eD2k/FTP 交给 Gopeed/Risuko 实现，把 HLS/DASH 与
//!   画质选择交给 XDM 实现，HTTP 直链走本模块的聚合核心。
//!
//! 本项目整体以 AGPL-3.0-or-later 发布，移植/借鉴部分保留上述上游版权说明。

use crate::{claim, finish_seg, init_segments, task_request_options, Engine, Seg, Task, CHUNK};
use reqwest::blocking::Client;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, CONTENT_RANGE, COOKIE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE,
    RETRY_AFTER,
};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_RETRIES_PER_CHUNK: u32 = 5;
const RETRY_BASE_MS: u64 = 100;
const RETRY_CAP_MS: u64 = 2_000;
const RETRY_AFTER_CAP: Duration = Duration::from_secs(10);
const PROGRESS_SAVE_INTERVAL: Duration = Duration::from_millis(400);
const STREAM_BUFFER: usize = 256 * 1024;
const CHUNK_BUFFER: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinRoute {
    /// 自研聚合 HTTP 核心：Range 校验、If-Range、断点校验、预分配、重试、单流降级。
    Http,
    /// Gopeed/Risuko 协议栈：BT、磁力、.torrent、eD2k、FTP/SFTP、m3u。
    Gopeed,
    /// XDM 流媒体栈：HLS/DASH、转封装、画质选择。
    Xdm,
}

/// A 引擎按协议选择各上游最强实现（“集合各自的长处”）。
pub fn classify_route(url: &str, kind: &str, options: &str) -> BuiltinRoute {
    let kind = kind.trim().to_ascii_lowercase();
    if matches!(kind.as_str(), "hls" | "dash" | "media" | "m3u8" | "mpd") {
        return BuiltinRoute::Xdm;
    }
    let lower = url.trim().to_ascii_lowercase();
    let path = lower.split(['?', '#']).next().unwrap_or(&lower);
    if lower.starts_with("magnet:")
        || lower.starts_with("ed2k:")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
        || lower.starts_with("sftp://")
        || matches!(kind.as_str(), "torrent" | "bt" | "magnet" | "ed2k" | "ftp" | "sftp")
        || path.ends_with(".torrent")
        || path.ends_with(".m3u")
    {
        return BuiltinRoute::Gopeed;
    }
    if path.ends_with(".m3u8") || path.ends_with(".mpd") {
        return BuiltinRoute::Xdm;
    }
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(options) {
        if map.get("xdm").map(|value| value.is_object()).unwrap_or(false) {
            return BuiltinRoute::Xdm;
        }
    }
    BuiltinRoute::Http
}

/// 统一任务入口：A 引擎按协议路由到对应上游最强模块。
pub fn run_builtin_task(eng: Arc<Engine>, t: Arc<Task>) {
    let options = t.options.lock().map(|value| value.clone()).unwrap_or_default();
    match classify_route(&t.url, &t.kind, &options) {
        BuiltinRoute::Gopeed => crate::run_gopeed_task(eng, t),
        BuiltinRoute::Xdm => crate::run_xdm_task(eng, t),
        BuiltinRoute::Http => run_builtin_http(eng, t),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProbeInfo {
    total: u64,
    accepts_ranges: bool,
    validator: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AttemptResult {
    Wrote(u64),
    RangeIgnored,
    Stopped,
    Retry {
        message: String,
        retry_after: Option<Duration>,
    },
    Fatal(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct BuiltinState {
    version: u32,
    url: String,
    total: u64,
    validator: Option<String>,
    updated_ms: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// 旁车断点状态路径：与其它引擎的 `.state` / `.gopeed` / `.ghd` 对应。
fn state_path(target: &Path) -> PathBuf {
    let mut raw = target.as_os_str().to_os_string();
    raw.push(".qwstate");
    PathBuf::from(raw)
}

/// 删除 A 引擎旁车状态；取消/删除任务时由统一入口调用。
pub fn remove_state(target: &Path) {
    let _ = fs::remove_file(state_path(target));
}

fn load_state(target: &Path) -> Option<BuiltinState> {
    let raw = fs::read_to_string(state_path(target)).ok()?;
    serde_json::from_str(&raw).ok()
}

static STATE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn save_state(target: &Path, state: &BuiltinState) -> Result<(), String> {
    let path = state_path(target);
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let data = serde_json::to_vec(state).map_err(|error| error.to_string())?;
    let seq = STATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp.{}.{}", std::process::id(), seq));
    let tmp = PathBuf::from(tmp_name);
    let result = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|error| error.to_string())?;
        file.write_all(&data).map_err(|error| error.to_string())?;
        // 先确保旁车内容真正落盘，再原子替换正式文件，避免断电后读到半截 JSON。
        file.sync_all().map_err(|error| error.to_string())?;
        drop(file);
        if let Err(first_error) = fs::rename(&tmp, &path) {
            if path.exists() {
                let _ = fs::remove_file(&path);
                fs::rename(&tmp, &path).map_err(|error| error.to_string())?;
            } else {
                return Err(first_error.to_string());
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
        return result;
    }
    if let Some(parent) = parent {
        // 目录项同步失败（如 Windows 不支持打开目录）不影响已完成的状态文件。
        let _ = File::open(parent).and_then(|dir| dir.sync_all());
    }
    Ok(())
}

/// 解析 `Content-Range: bytes start-end/total`（total 可为 `*`）。
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let total = match total.trim() {
        "*" => None,
        raw => Some(raw.parse::<u64>().ok()?),
    };
    let (start, end) = range.trim().split_once('-')?;
    Some((
        start.trim().parse::<u64>().ok()?,
        end.trim().parse::<u64>().ok()?,
        total,
    ))
}

/// 解析 416 响应中的 `Content-Range: bytes */total`。
fn parse_unsatisfied_total(value: &str) -> Option<u64> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    if range.trim() != "*" {
        return None;
    }
    total.trim().parse::<u64>().ok()
}

/// 优先强 ETag（`If-Range` 不接受弱 ETag），否则退回 Last-Modified。
fn strong_validator(headers: &HeaderMap) -> Option<String> {
    if let Some(etag) = headers.get(ETAG).and_then(|value| value.to_str().ok()) {
        let etag = etag.trim();
        if !etag.is_empty() && !etag.starts_with("W/") {
            return Some(etag.to_string());
        }
    }
    headers
        .get(LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn retry_after_duration(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<f64>() {
        if secs < 0.0 || !secs.is_finite() {
            return None;
        }
        return Some(Duration::from_secs_f64(secs).min(RETRY_AFTER_CAP));
    }
    // Retry-After 也允许 HTTP-date（RFC 9110）；已过期按立即重试处理。
    let when = httpdate::parse_http_date(raw).ok()?;
    let delay = when.duration_since(SystemTime::now()).unwrap_or(Duration::ZERO);
    Some(delay.min(RETRY_AFTER_CAP))
}

fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.min(8);
    let millis = RETRY_BASE_MS.saturating_mul(1u64 << shift).min(RETRY_CAP_MS);
    Duration::from_millis(millis)
}

fn retryable_status(code: u16) -> bool {
    matches!(code, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

fn build_client(
    profile: &crate::engines::EngineProfile,
    options: &crate::TaskRequestOptions,
) -> Result<Client, String> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    if let Some(custom) = &options.headers {
        for (key, value) in custom {
            if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(key.as_bytes()), HeaderValue::from_str(value)) {
                headers.insert(name, value);
            }
        }
    }
    if let Some(cookie) = options.cookie.as_deref() {
        if let Ok(value) = HeaderValue::from_str(cookie) {
            headers.insert(COOKIE, value);
        }
    }
    if options.username.is_some() || options.password.is_some() {
        use base64::Engine as _;
        let raw = format!(
            "{}:{}",
            options.username.as_deref().unwrap_or_default(),
            options.password.as_deref().unwrap_or_default()
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
        if let Ok(value) = HeaderValue::from_str(&format!("Basic {encoded}")) {
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
    }
    let builder = Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .user_agent(profile.user_agent)
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::limited(10));
    builder.build().map_err(|error| error.to_string())
}

/// 探测入口：一次 `bytes=0-0` 请求同时拿到总长、Range 能力与校验器。
fn probe(client: &Client, url: &str) -> Result<ProbeInfo, String> {
    let resp = client
        .get(url)
        .header(RANGE, "bytes=0-0")
        .send()
        .map_err(|error| error.to_string())?;
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let validator = strong_validator(&headers);
    match status {
        206 => {
            let parsed = headers
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range)
                .ok_or_else(|| "服务器返回 206 但缺少合法的 Content-Range".to_string())?;
            let (start, _end, total) = parsed;
            if start != 0 {
                return Err("服务器返回的 Content-Range 起点不是 0".to_string());
            }
            let Some(total) = total else {
                return Err("服务器返回 206 但总大小未知".to_string());
            };
            Ok(ProbeInfo {
                total,
                accepts_ranges: total > 0,
                validator,
            })
        }
        200 => {
            let total = headers
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(0);
            Ok(ProbeInfo {
                total,
                accepts_ranges: false,
                validator,
            })
        }
        416 => {
            let empty = headers
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_unsatisfied_total)
                .map(|total| total == 0)
                .unwrap_or(false);
            if empty {
                Ok(ProbeInfo {
                    total: 0,
                    accepts_ranges: false,
                    validator,
                })
            } else {
                Err("HTTP 416 Range Not Satisfiable".to_string())
            }
        }
        _ if status >= 400 => Err(format!("HTTP {status}")),
        _ => Err(format!("HTTP {status}")),
    }
}

/// 断点续传必须同时满足：旁车存在且 URL/总长/校验器一致、分段合法、目标文件
/// 已经包含所有分段已写入的字节范围。任一不满足都从 0 重新下载，避免跨版本拼接。
fn can_resume(state: Option<&BuiltinState>, url: &str, probe: &ProbeInfo, segs: &[Seg], file_len: u64) -> bool {
    if segs.is_empty() || probe.total == 0 || !probe.accepts_ranges {
        return false;
    }
    let Some(state) = state else {
        return false;
    };
    if state.url != url || state.total != probe.total || state.validator != probe.validator {
        return false;
    }
    let mut required = 0u64;
    for seg in segs {
        if seg.start >= seg.end || seg.end > probe.total || seg.written > seg.end - seg.start {
            return false;
        }
        required = required.max(seg.start.saturating_add(seg.written));
    }
    file_len >= required
}

fn fail_builtin(eng: &Arc<Engine>, t: &Arc<Task>, message: impl Into<String>) {
    *t.error.lock().unwrap_or_else(|error| error.into_inner()) = message.into();
    t.speed.store(0, Ordering::Relaxed);
    t.status.store(4, Ordering::Relaxed);
    eng.save(t);
}

struct ProgressReporter {
    inner: Mutex<(Instant, u64)>,
}

impl ProgressReporter {
    fn new() -> Self {
        Self {
            inner: Mutex::new((Instant::now(), 0)),
        }
    }

    fn report(&self, eng: &Arc<Engine>, t: &Arc<Task>, file: &File) {
        let mut slot = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        let elapsed = now.duration_since(slot.0).as_secs_f64();
        if elapsed < PROGRESS_SAVE_INTERVAL.as_secs_f64() {
            return;
        }
        let done = t.done.load(Ordering::Relaxed);
        let delta = done.saturating_sub(slot.1);
        t.speed
            .store((delta as f64 / elapsed.max(0.001)) as u64, Ordering::Relaxed);
        *slot = (now, done);
        drop(slot);
        // 先确保已写入的数据落到磁盘，再持久化任务进度；避免断电后进度领先于数据。
        let _ = file.sync_data();
        eng.save(t);
    }
}

struct LimiterState {
    next_slot: Instant,
    kbps: u64,
}

/// 全局限速器：所有 worker 共享同一条时间轴。
/// 旧实现按总连接数静态均分带宽，尾部只剩 1 个 worker 时只能跑 1/conns 的限速额度；
/// 共享时间轴既能在多线程间平滑分配，也能在单线程收尾时用满整个限速额度。
struct BandwidthLimiter {
    state: Mutex<LimiterState>,
}

impl BandwidthLimiter {
    fn new() -> Self {
        Self {
            state: Mutex::new(LimiterState {
                next_slot: Instant::now(),
                kbps: 0,
            }),
        }
    }

    fn reserve(&self, eng: &Arc<Engine>, bytes: usize) -> Option<Duration> {
        let limit = eng.limit_kbps.load(Ordering::Relaxed);
        if limit == 0 || bytes == 0 {
            return None;
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        if state.kbps != limit || state.next_slot < now {
            state.next_slot = now;
            state.kbps = limit;
        }
        let delay = state.next_slot.saturating_duration_since(now);
        let bytes_per_second = limit as f64 * 1024.0;
        state.next_slot += Duration::from_secs_f64(bytes as f64 / bytes_per_second);
        if delay > Duration::from_millis(2) {
            Some(delay)
        } else {
            None
        }
    }
}

fn throttle_wait(eng: &Arc<Engine>, bytes: usize, limiter: &BandwidthLimiter, t: &Task, abort: Option<&AtomicBool>) {
    if let Some(delay) = limiter.reserve(eng, bytes) {
        sleep_interruptible(delay, t, abort);
    }
}

fn sleep_interruptible(duration: Duration, t: &Task, abort: Option<&AtomicBool>) {
    let started = Instant::now();
    while started.elapsed() < duration {
        let aborted = abort.map(|flag| flag.load(Ordering::Relaxed)).unwrap_or(false);
        if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) || aborted {
            break;
        }
        let remaining = duration.saturating_sub(started.elapsed());
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

fn set_fatal(fatal: &Mutex<Option<String>>, abort: &AtomicBool, message: String) {
    let mut slot = fatal.lock().unwrap_or_else(|error| error.into_inner());
    if slot.is_none() {
        *slot = Some(message);
    }
    abort.store(true, Ordering::Relaxed);
}

fn response_matches_validator(headers: &HeaderMap, validator: &str) -> bool {
    if validator.starts_with('"') {
        return headers
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(|etag| etag.trim() == validator)
            .unwrap_or(false);
    }
    headers
        .get(LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .map(|modified| modified.trim() == validator)
        .unwrap_or(false)
}

/// 单次 Range 请求。只有 206 + 合法 `Content-Range` + 起点匹配才允许写盘。
fn attempt_range_chunk(
    eng: &Arc<Engine>,
    t: &Arc<Task>,
    client: &Client,
    file: &mut File,
    idx: usize,
    total: u64,
    validator: Option<&str>,
    progress: &ProgressReporter,
    limiter: &BandwidthLimiter,
    abort: &AtomicBool,
    buf: &mut [u8],
) -> AttemptResult {
    let (pos, end) = {
        let segs = t.segs.lock().unwrap_or_else(|error| error.into_inner());
        let Some(seg) = segs.get(idx) else {
            return AttemptResult::Stopped;
        };
        if seg.done {
            return AttemptResult::Stopped;
        }
        (seg.start + seg.written, seg.end)
    };
    if pos >= end {
        finish_seg(&t.segs, idx);
        return AttemptResult::Wrote(0);
    }
    let want = (end - pos).min(CHUNK);
    let mut request = client
        .get(&t.url)
        .header(RANGE, format!("bytes={}-{}", pos, pos + want - 1));
    if let Some(validator) = validator {
        request = request.header(IF_RANGE, validator);
    }
    let resp = match request.send() {
        Ok(resp) => resp,
        Err(error) => {
            return AttemptResult::Retry {
                message: error.to_string(),
                retry_after: None,
            }
        }
    };
    let code = resp.status().as_u16();
    let headers = resp.headers().clone();
    if code == 200 {
        // 服务器忽略 Range 或 If-Range 校验失败：由主线程从头走单流，不能把 200 内容写进分片。
        return AttemptResult::RangeIgnored;
    }
    if code == 206 {
        if let Some(validator) = validator {
            if !response_matches_validator(&headers, validator) {
                return AttemptResult::RangeIgnored;
            }
        }
    } else if retryable_status(code) {
        return AttemptResult::Retry {
            message: format!("HTTP {code}"),
            retry_after: retry_after_duration(&headers),
        };
    } else if code == 416 {
        return AttemptResult::Fatal("服务器返回 HTTP 416，Range 已越界".to_string());
    } else {
        return AttemptResult::Fatal(format!("HTTP {code}"));
    }

    let Some((range_start, range_end, range_total)) = headers
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range)
    else {
        return AttemptResult::Fatal("206 响应缺少合法的 Content-Range".to_string());
    };
    if range_start != pos {
        return AttemptResult::Fatal(format!("服务器返回的 Range 起点不匹配：请求 {pos}，响应 {range_start}"));
    }
    if range_total != Some(total) {
        return AttemptResult::RangeIgnored;
    }
    if range_end < range_start || range_end >= total {
        return AttemptResult::Fatal("服务器返回的 Content-Range 终点非法".to_string());
    }
    let expected = (range_end - range_start + 1).min(want);
    let mut body = resp.take(expected);
    let mut wrote = 0u64;
    loop {
        if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) || wrote >= expected {
            break;
        }
        match body.read(buf) {
            Ok(0) => break,
            Ok(n) => {
                let (seg_start, cur_end, written) = {
                    let segs = t.segs.lock().unwrap_or_else(|error| error.into_inner());
                    match segs.get(idx) {
                        Some(seg) => (seg.start, seg.end, seg.written),
                        None => break,
                    }
                };
                let cur_pos = seg_start + written;
                if cur_pos >= cur_end {
                    break;
                }
                let allow = (cur_end - cur_pos).min(n as u64).min(expected.saturating_sub(wrote)) as usize;
                if allow == 0 {
                    break;
                }
                if file.seek(SeekFrom::Start(cur_pos)).is_err() || file.write_all(&buf[..allow]).is_err() {
                    return AttemptResult::Fatal("写入目标文件失败".to_string());
                }
                {
                    let mut segs = t.segs.lock().unwrap_or_else(|error| error.into_inner());
                    if let Some(seg) = segs.get_mut(idx) {
                        if seg.start == seg_start {
                            seg.written = (seg.written + allow as u64).min(seg.end - seg.start);
                        }
                    }
                }
                t.done.fetch_add(allow as u64, Ordering::Relaxed);
                wrote += allow as u64;
                progress.report(eng, t, file);
                throttle_wait(eng, allow, limiter, t, Some(abort));
            }
            Err(error) => {
                if wrote > 0 {
                    return AttemptResult::Wrote(wrote);
                }
                return AttemptResult::Retry {
                    message: error.to_string(),
                    retry_after: None,
                };
            }
        }
    }
    if wrote > 0 {
        AttemptResult::Wrote(wrote)
    } else {
        AttemptResult::Retry {
            message: "响应提前结束且未收到数据".to_string(),
            retry_after: None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_range_worker(
    eng: Arc<Engine>,
    t: Arc<Task>,
    client: Client,
    idx_worker: u16,
    total: u64,
    validator: Option<String>,
    abort: Arc<AtomicBool>,
    range_ignored: Arc<AtomicBool>,
    fatal: Arc<Mutex<Option<String>>>,
    progress: Arc<ProgressReporter>,
    limiter: Arc<BandwidthLimiter>,
) {
    let path = PathBuf::from(&t.dir).join(t.output_name());
    let mut file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => file,
        Err(error) => {
            set_fatal(&fatal, &abort, format!("无法打开目标文件: {error}"));
            return;
        }
    };
    // 每个 worker 复用一块读缓冲，避免每 1 MiB 分片都重新分配 64 KiB。
    let mut read_buf = vec![0u8; CHUNK_BUFFER];
    loop {
        if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) || abort.load(Ordering::Relaxed) {
            break;
        }
        let Some(idx) = claim(&t.segs, idx_worker) else {
            break;
        };
        let mut failures = 0u32;
        loop {
            if t.stop.load(Ordering::Relaxed)
                || t.pause.load(Ordering::Relaxed)
                || abort.load(Ordering::Relaxed)
                || range_ignored.load(Ordering::Relaxed)
            {
                break;
            }
            let (pos, end) = {
                let segs = t.segs.lock().unwrap_or_else(|error| error.into_inner());
                match segs.get(idx) {
                    Some(seg) if !seg.done => (seg.start + seg.written, seg.end),
                    _ => break,
                }
            };
            if pos >= end {
                finish_seg(&t.segs, idx);
                break;
            }
            match attempt_range_chunk(
                &eng,
                &t,
                &client,
                &mut file,
                idx,
                total,
                validator.as_deref(),
                &progress,
                &limiter,
                &abort,
                &mut read_buf,
            ) {
                AttemptResult::Wrote(n) => {
                    if n == 0 {
                        failures += 1;
                    } else {
                        failures = 0;
                    }
                }
                AttemptResult::RangeIgnored => {
                    range_ignored.store(true, Ordering::Relaxed);
                    break;
                }
                AttemptResult::Stopped => break,
                AttemptResult::Retry { message, retry_after } => {
                    failures += 1;
                    if failures > MAX_RETRIES_PER_CHUNK {
                        set_fatal(
                            &fatal,
                            &abort,
                            format!("分片重试 {MAX_RETRIES_PER_CHUNK} 次仍失败: {message}"),
                        );
                        break;
                    }
                    let delay = retry_after.unwrap_or_else(|| backoff_delay(failures - 1));
                    sleep_interruptible(delay, &t, Some(&abort));
                }
                AttemptResult::Fatal(message) => {
                    set_fatal(&fatal, &abort, message);
                    break;
                }
            }
            if failures > MAX_RETRIES_PER_CHUNK {
                break;
            }
        }
        if range_ignored.load(Ordering::Relaxed) || abort.load(Ordering::Relaxed) {
            break;
        }
    }
    let _ = file.sync_data();
}

/// 单流降级/无 Range 服务：从头写入并截断文件；支持未知长度（chunked）。
fn run_sequential(eng: &Arc<Engine>, t: &Arc<Task>, path: &Path, client: &Client) {
    t.segs.lock().unwrap_or_else(|error| error.into_inner()).clear();
    t.done.store(0, Ordering::Relaxed);
    // 单流从头开始，旧探测总长已失效；按本次响应重新确定，未知长度时结束时回填实际字节数。
    t.total.store(0, Ordering::Relaxed);
    t.speed.store(0, Ordering::Relaxed);
    remove_state(path);
    let mut file = match OpenOptions::new().create(true).write(true).truncate(true).open(path) {
        Ok(file) => file,
        Err(error) => {
            fail_builtin(eng, t, format!("无法创建文件: {error}"));
            return;
        }
    };
    let mut resp = match client.get(&t.url).send() {
        Ok(resp) if resp.status().is_success() => {
            let code = resp.status().as_u16();
            if code == 206 {
                let starts_zero = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_content_range)
                    .map(|(start, _, _)| start == 0)
                    .unwrap_or(false);
                if !starts_zero {
                    fail_builtin(eng, t, "单流响应返回了非 0 起点的 206".to_string());
                    return;
                }
            }
            resp
        }
        Ok(resp) => {
            fail_builtin(eng, t, format!("HTTP {}", resp.status()));
            return;
        }
        Err(error) => {
            fail_builtin(eng, t, error.to_string());
            return;
        }
    };
    if let Some(length) = resp.content_length() {
        t.total.store(length, Ordering::Relaxed);
        if length > 0 {
            // 顺序流同样在拿到总长后预先分配连续空间，降低末尾碎片和写到一半才暴露空间不足的风险。
            if let Err(error) = file.set_len(length) {
                fail_builtin(eng, t, format!("预分配文件失败: {error}"));
                return;
            }
        }
    }
    let limiter = BandwidthLimiter::new();
    let mut last = Instant::now();
    let mut last_done = 0u64;
    let mut buf = vec![0u8; STREAM_BUFFER];
    let mut read_error = None;
    loop {
        if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
            break;
        }
        match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if file.write_all(&buf[..n]).is_err() {
                    read_error = Some("写入目标文件失败".to_string());
                    break;
                }
                t.done.fetch_add(n as u64, Ordering::Relaxed);
                if last.elapsed() >= PROGRESS_SAVE_INTERVAL {
                    let elapsed = last.elapsed().as_secs_f64().max(0.001);
                    let done = t.done.load(Ordering::Relaxed);
                    t.speed.store(
                        (done.saturating_sub(last_done) as f64 / elapsed) as u64,
                        Ordering::Relaxed,
                    );
                    last = Instant::now();
                    last_done = done;
                    let _ = file.sync_data();
                    eng.save(t);
                }
                throttle_wait(eng, n, &limiter, t, None);
            }
            Err(error) => {
                if !t.stop.load(Ordering::Relaxed) && !t.pause.load(Ordering::Relaxed) {
                    read_error = Some(format!("读取响应失败: {error}"));
                }
                break;
            }
        }
    }
    t.speed.store(0, Ordering::Relaxed);
    if t.stop.load(Ordering::Relaxed) {
        t.status.store(5, Ordering::Relaxed);
        remove_state(path);
        eng.save(t);
        return;
    }
    if t.pause.load(Ordering::Relaxed) {
        t.status.store(2, Ordering::Relaxed);
        eng.save(t);
        return;
    }
    if let Some(error) = read_error {
        fail_builtin(eng, t, error);
        return;
    }
    let done = t.done.load(Ordering::Relaxed);
    let total = t.total.load(Ordering::Relaxed);
    if total > 0 && done < total {
        fail_builtin(eng, t, format!("下载不完整: {done}/{total}"));
        return;
    }
    if total == 0 {
        t.total.store(done, Ordering::Relaxed);
    }
    t.done.store(done, Ordering::Relaxed);
    t.status.store(3, Ordering::Relaxed);
    remove_state(path);
    eng.save(t);
}

/// A 引擎 HTTP 聚合核心。
fn run_builtin_http(eng: Arc<Engine>, t: Arc<Task>) {
    let profile = *crate::engines::profile_for(&t.engine);
    let options = task_request_options(&t);
    let client = match build_client(&profile, &options) {
        Ok(client) => client,
        Err(error) => {
            fail_builtin(&eng, &t, format!("创建 HTTP 客户端失败: {error}"));
            return;
        }
    };
    let path = PathBuf::from(&t.dir).join(t.output_name());
    if let Some(parent) = path.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            fail_builtin(&eng, &t, format!("无法创建目录: {error}"));
            return;
        }
    }
    t.status.store(1, Ordering::Relaxed);
    let probe_info = match probe(&client, &t.url) {
        Ok(info) => info,
        Err(error) => {
            fail_builtin(&eng, &t, error);
            return;
        }
    };
    let state = load_state(&path);
    let existing_segs = t.segs.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let file_len = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    let resume = can_resume(state.as_ref(), &t.url, &probe_info, &existing_segs, file_len);
    t.total.store(probe_info.total, Ordering::Relaxed);
    if resume {
        let written: u64 = existing_segs.iter().map(|seg| seg.written).sum();
        t.done.store(written, Ordering::Relaxed);
    } else {
        t.segs.lock().unwrap_or_else(|error| error.into_inner()).clear();
        t.done.store(0, Ordering::Relaxed);
        if let Ok(file) = OpenOptions::new().write(true).open(&path) {
            let _ = file.set_len(0);
        }
        remove_state(&path);
    }
    // 预分配：与 XDM/常见下载器一致先把目标文件扩到总长，避免末尾碎片与空间不足导致半途失败。
    match OpenOptions::new().create(true).read(true).write(true).open(&path) {
        Ok(file) => {
            let target_len = if probe_info.total > 0 { probe_info.total } else { 0 };
            if let Err(error) = file.set_len(target_len) {
                fail_builtin(&eng, &t, format!("预分配文件失败: {error}"));
                return;
            }
        }
        Err(error) => {
            fail_builtin(&eng, &t, format!("无法创建文件: {error}"));
            return;
        }
    }
    if !resume && probe_info.accepts_ranges {
        let _ = save_state(
            &path,
            &BuiltinState {
                version: 1,
                url: t.url.clone(),
                total: probe_info.total,
                validator: probe_info.validator.clone(),
                updated_ms: now_ms(),
            },
        );
    }
    if !probe_info.accepts_ranges || probe_info.total == 0 {
        run_sequential(&eng, &t, &path, &client);
        return;
    }
    let conns = t.conns.min(profile.max_conns).max(1);
    let need_init_segments = {
        let segs = t.segs.lock().unwrap_or_else(|error| error.into_inner());
        segs.is_empty()
    };
    if need_init_segments {
        let segs = init_segments(&t, probe_info.total, conns);
        *t.segs.lock().unwrap_or_else(|error| error.into_inner()) = segs;
    }

    let abort = Arc::new(AtomicBool::new(false));
    let range_ignored = Arc::new(AtomicBool::new(false));
    let fatal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let progress = Arc::new(ProgressReporter::new());
    let limiter = Arc::new(BandwidthLimiter::new());
    // 新下载也必须携带强校验器逐片校验：服务器中途换文件时立即降级重下，避免新旧内容拼接。
    let validator = probe_info.validator.clone();
    let mut handles = Vec::new();
    for worker in 0..conns {
        let eng2 = eng.clone();
        let t2 = t.clone();
        let client2 = client.clone();
        let abort2 = abort.clone();
        let range_ignored2 = range_ignored.clone();
        let fatal2 = fatal.clone();
        let progress2 = progress.clone();
        let limiter2 = limiter.clone();
        let validator2 = validator.clone();
        let wid = (worker + 1) as u16;
        let handle = thread::Builder::new().stack_size(256 * 1024).spawn(move || {
            run_range_worker(
                eng2,
                t2,
                client2,
                wid,
                probe_info.total,
                validator2,
                abort2,
                range_ignored2,
                fatal2,
                progress2,
                limiter2,
            );
        });
        match handle {
            Ok(handle) => handles.push(handle),
            Err(error) => {
                set_fatal(&fatal, &abort, format!("启动下载线程失败: {error}"));
                break;
            }
        }
    }
    for handle in handles {
        let _ = handle.join();
    }
    t.speed.store(0, Ordering::Relaxed);
    if t.stop.load(Ordering::Relaxed) {
        t.status.store(5, Ordering::Relaxed);
        remove_state(&path);
        eng.save(&t);
        return;
    }
    if t.pause.load(Ordering::Relaxed) {
        t.status.store(2, Ordering::Relaxed);
        eng.save(&t);
        return;
    }
    let fatal_message = fatal.lock().unwrap_or_else(|error| error.into_inner()).clone();
    if fatal_message.is_none() && range_ignored.load(Ordering::Relaxed) {
        run_sequential(&eng, &t, &path, &client);
        return;
    }
    if let Some(message) = fatal_message {
        fail_builtin(&eng, &t, message);
        return;
    }
    let segs = t.segs.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let done = t.done.load(Ordering::Relaxed);
    if done >= probe_info.total && !segs.is_empty() && segs.iter().all(|seg| seg.done) {
        t.total.store(probe_info.total, Ordering::Relaxed);
        t.done.store(probe_info.total, Ordering::Relaxed);
        t.status.store(3, Ordering::Relaxed);
        remove_state(&path);
    } else {
        fail_builtin(&eng, &t, "下载中断");
        return;
    }
    eng.save(&t);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qwget-builtin-{}-{}-{}", name, std::process::id(), now_ms()));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn router_selects_best_upstream_by_protocol() {
        assert_eq!(
            classify_route("magnet:?xt=urn:btih:abc", "http", ""),
            BuiltinRoute::Gopeed
        );
        assert_eq!(
            classify_route("https://example.com/a.torrent?x=1", "http", ""),
            BuiltinRoute::Gopeed
        );
        assert_eq!(
            classify_route("ed2k://|file|a.bin|10|0123456789ABCDEF|/", "http", ""),
            BuiltinRoute::Gopeed
        );
        assert_eq!(
            classify_route("ftp://example.com/a.bin", "http", ""),
            BuiltinRoute::Gopeed
        );
        assert_eq!(
            classify_route("https://example.com/live.m3u8?token=1", "http", ""),
            BuiltinRoute::Xdm
        );
        assert_eq!(
            classify_route("https://example.com/manifest.mpd", "http", ""),
            BuiltinRoute::Xdm
        );
        assert_eq!(
            classify_route("https://example.com/a.bin", "http", r#"{"xdm":{"quality":1}}"#),
            BuiltinRoute::Xdm
        );
        assert_eq!(
            classify_route("https://example.com/a.bin", "http", ""),
            BuiltinRoute::Http
        );
        assert_eq!(
            classify_route("https://example.com/a.bin", "http", r#"{"headers":{"X-A":"1"}}"#),
            BuiltinRoute::Http
        );
    }

    #[test]
    fn content_range_and_backoff_follow_rfc_boundaries() {
        assert_eq!(parse_content_range("bytes 0-0/12345"), Some((0, 0, Some(12345))));
        assert_eq!(parse_content_range("bytes 100-199/*"), Some((100, 199, None)));
        assert_eq!(parse_content_range("bytes */0"), None);
        assert_eq!(parse_unsatisfied_total("bytes */0"), Some(0));
        assert_eq!(parse_unsatisfied_total("bytes 0-1/2"), None);
        assert_eq!(backoff_delay(0), Duration::from_millis(100));
        assert_eq!(backoff_delay(1), Duration::from_millis(200));
        assert_eq!(backoff_delay(10), Duration::from_millis(2000));
        assert!(retryable_status(429));
        assert!(retryable_status(503));
        assert!(!retryable_status(404));
    }

    #[test]
    fn retry_after_supports_seconds_and_http_date_with_cap() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("0.5"));
        let delay = retry_after_duration(&headers).unwrap();
        assert!(
            delay >= Duration::from_millis(490) && delay <= Duration::from_millis(510),
            "{delay:?}"
        );
        headers.insert(RETRY_AFTER, HeaderValue::from_static("999"));
        assert_eq!(retry_after_duration(&headers), Some(RETRY_AFTER_CAP));
        let future = SystemTime::now() + Duration::from_secs(60);
        let raw = httpdate::fmt_http_date(future);
        headers.insert(RETRY_AFTER, HeaderValue::from_str(&raw).unwrap());
        assert_eq!(retry_after_duration(&headers), Some(RETRY_AFTER_CAP));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("not-a-date"));
        assert_eq!(retry_after_duration(&headers), None);
    }

    #[test]
    fn validator_matching_requires_present_and_equal_header() {
        let empty = HeaderMap::new();
        assert!(!response_matches_validator(&empty, "\"v1\""));
        let mut headers = HeaderMap::new();
        headers.insert(ETAG, HeaderValue::from_static("\"v1\""));
        assert!(response_matches_validator(&headers, "\"v1\""));
        assert!(!response_matches_validator(&headers, "\"v2\""));
        headers.remove(ETAG);
        headers.insert(LAST_MODIFIED, HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"));
        assert!(response_matches_validator(&headers, "Wed, 21 Oct 2015 07:28:00 GMT"));
        assert!(!response_matches_validator(&empty, "Wed, 21 Oct 2015 07:28:00 GMT"));
    }

    #[test]
    fn resume_requires_matching_validator_and_written_prefix() {
        let probe = ProbeInfo {
            total: 1000,
            accepts_ranges: true,
            validator: Some("\"v1\"".to_string()),
        };
        let segs = vec![Seg {
            start: 0,
            end: 500,
            written: 200,
            owner: 0,
            done: false,
        }];
        let state = BuiltinState {
            version: 1,
            url: "https://example.com/a.bin".to_string(),
            total: 1000,
            validator: Some("\"v1\"".to_string()),
            updated_ms: 0,
        };
        assert!(can_resume(
            Some(&state),
            "https://example.com/a.bin",
            &probe,
            &segs,
            1000
        ));
        let mut changed = state.clone();
        changed.validator = Some("\"v2\"".to_string());
        assert!(!can_resume(
            Some(&changed),
            "https://example.com/a.bin",
            &probe,
            &segs,
            1000
        ));
        assert!(!can_resume(
            Some(&state),
            "https://example.com/a.bin",
            &probe,
            &segs,
            100
        ));
        let mut bad_seg = segs.clone();
        bad_seg[0].written = 600;
        assert!(!can_resume(
            Some(&state),
            "https://example.com/a.bin",
            &probe,
            &bad_seg,
            1000
        ));
    }

    #[test]
    fn state_roundtrip_and_remove_are_sidecar_only() {
        let dir = temp_dir("state");
        let target = dir.join("file.bin");
        fs::write(&target, b"abc").unwrap();
        let state = BuiltinState {
            version: 1,
            url: "https://example.com/a.bin".to_string(),
            total: 3,
            validator: Some("\"v1\"".to_string()),
            updated_ms: 7,
        };
        save_state(&target, &state).unwrap();
        assert_eq!(load_state(&target), Some(state));
        assert!(state_path(&target).exists());
        let leftovers: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "状态文件写完不应残留临时文件: {leftovers:?}");
        remove_state(&target);
        assert!(!state_path(&target).exists());
        assert!(target.exists(), "删除旁车状态不能删除用户文件");
        let _ = fs::remove_dir_all(&dir);
    }

    fn serve_range_requests(
        server: tiny_http::Server,
        body: Vec<u8>,
        stop: Arc<AtomicBool>,
        mut fail_once: bool,
        mut ignore_range_after_probe: bool,
    ) {
        let mut probe_seen = false;
        while !stop.load(Ordering::Relaxed) {
            let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(100)) else {
                continue;
            };
            let range = req
                .headers()
                .iter()
                .find(|header| header.field.equiv("Range"))
                .map(|header| header.value.as_str().to_string());
            let is_probe = range.as_deref() == Some("bytes=0-0");
            if ignore_range_after_probe && !is_probe && range.is_some() {
                let _ = req.respond(tiny_http::Response::from_data(body.clone()));
                continue;
            }
            if fail_once && probe_seen {
                fail_once = false;
                let _ = req.respond(
                    tiny_http::Response::from_string("busy")
                        .with_status_code(503)
                        .with_header(tiny_http::Header::from_bytes(&b"Retry-After"[..], &b"0"[..]).unwrap()),
                );
                continue;
            }
            if let Some(spec) = range.as_deref().and_then(|r| r.strip_prefix("bytes=")) {
                let mut parts = spec.split('-');
                let start = parts.next().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                let end = parts
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(body.len().saturating_sub(1))
                    .min(body.len().saturating_sub(1));
                let slice = body[start..=end].to_vec();
                let resp = tiny_http::Response::from_data(slice)
                    .with_status_code(206)
                    .with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Range"[..],
                            format!("bytes {start}-{end}/{}", body.len()).as_bytes(),
                        )
                        .unwrap(),
                    )
                    .with_header(tiny_http::Header::from_bytes(&b"ETag"[..], &b"\"etag-v1\""[..]).unwrap());
                let _ = req.respond(resp);
                if is_probe {
                    probe_seen = true;
                }
            } else {
                let resp = tiny_http::Response::from_data(body.clone())
                    .with_header(tiny_http::Header::from_bytes(&b"ETag"[..], &b"\"etag-v1\""[..]).unwrap());
                let _ = req.respond(resp);
            }
        }
    }

    fn wait_done(eng: &Arc<Engine>, id: i64) -> bool {
        for _ in 0..200 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            let status = t.status.load(Ordering::Relaxed);
            if status == 3 {
                return true;
            }
            if status == 4 {
                return false;
            }
        }
        false
    }

    #[test]
    fn builtin_http_retries_503_and_verifies_206() {
        let body: Vec<u8> = (0..400_000u32).map(|i| (i % 251) as u8).collect();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let body2 = body.clone();
        let server_thread = thread::spawn(move || {
            serve_range_requests(server, body2, stop2, true, false);
        });
        let dir = temp_dir("retry");
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/file.bin"),
            dir.to_str().unwrap(),
            "file.bin",
            4,
            "http",
            "builtin",
        );
        eng.start(id);
        let ok = wait_done(&eng, id);
        stop.store(true, Ordering::Relaxed);
        let _ = server_thread.join();
        assert!(ok, "task did not finish: {:?}", eng.list());
        let got = fs::read(dir.join("file.bin")).unwrap();
        assert_eq!(got, body);
        assert!(!state_path(&dir.join("file.bin")).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_http_falls_back_to_single_stream_when_range_is_ignored() {
        let body: Vec<u8> = (0..350_000u32).map(|i| (i % 249) as u8).collect();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let body2 = body.clone();
        let server_thread = thread::spawn(move || {
            serve_range_requests(server, body2, stop2, false, true);
        });
        let dir = temp_dir("fallback");
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/file.bin"),
            dir.to_str().unwrap(),
            "file.bin",
            2,
            "http",
            "builtin",
        );
        eng.start(id);
        let ok = wait_done(&eng, id);
        stop.store(true, Ordering::Relaxed);
        let _ = server_thread.join();
        assert!(ok, "task did not finish: {:?}", eng.list());
        let got = fs::read(dir.join("file.bin")).unwrap();
        assert_eq!(got, body);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_http_restarts_when_validator_changes_after_probe() {
        let old_body: Vec<u8> = (0..300_000u32).map(|i| (i % 241) as u8).collect();
        let new_body: Vec<u8> = (0..280_000u32).map(|i| ((i * 3) % 239) as u8).collect();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let server_thread = {
            let stop = stop.clone();
            let old_body = old_body.clone();
            let new_body = new_body.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(100)) else {
                        continue;
                    };
                    let range = req
                        .headers()
                        .iter()
                        .find(|header| header.field.equiv("Range"))
                        .map(|header| header.value.as_str().to_string());
                    let is_probe = range.as_deref() == Some("bytes=0-0");
                    let (body, etag) = if is_probe {
                        (&old_body, "\"etag-v1\"")
                    } else {
                        (&new_body, "\"etag-v2\"")
                    };
                    let mut resp = if let Some(spec) = range.as_deref().and_then(|value| value.strip_prefix("bytes=")) {
                        let mut parts = spec.split('-');
                        let start = parts.next().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                        let end = parts
                            .next()
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(body.len().saturating_sub(1))
                            .min(body.len().saturating_sub(1));
                        tiny_http::Response::from_data(body[start..=end].to_vec())
                            .with_status_code(206)
                            .with_header(
                                tiny_http::Header::from_bytes(
                                    &b"Content-Range"[..],
                                    format!("bytes {start}-{end}/{}", body.len()).as_bytes(),
                                )
                                .unwrap(),
                            )
                    } else {
                        tiny_http::Response::from_data(body.clone())
                    };
                    resp = resp.with_header(tiny_http::Header::from_bytes(&b"ETag"[..], etag.as_bytes()).unwrap());
                    let _ = req.respond(resp);
                }
            })
        };
        let dir = temp_dir("validator-change");
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/file.bin"),
            dir.to_str().unwrap(),
            "file.bin",
            2,
            "http",
            "builtin",
        );
        eng.start(id);
        let ok = wait_done(&eng, id);
        stop.store(true, Ordering::Relaxed);
        let _ = server_thread.join();
        assert!(
            ok,
            "validator change should fall back to a fresh single stream: {:?}",
            eng.list()
        );
        assert_eq!(fs::read(dir.join("file.bin")).unwrap(), new_body);
        let _ = fs::remove_dir_all(&dir);
    }
}
