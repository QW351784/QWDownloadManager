//! IDM 兼容层下载执行器：探测、多连接 Range 分段、断点续传（`.idm.part` +
//! `.idm.state.json`）、Range 被忽略时单流降级、暂停/取消、分类目录与唯一命名。
//!
//! `Engine::add` 已按分类调整 `Task.dir`；本模块负责实际字节传输与状态落盘。

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use crate::{Engine, Seg, Task};

use super::{current_idm_config, parse_idm_task_options, IdmConfig, IdmTaskSpec};

const MIN_SEGMENT_SIZE: u64 = 512 * 1024;
const IO_CHUNK: usize = 64 * 1024;
const STATE_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct IdmSegment {
    start: u64,
    end: u64,
    written: u64,
    done: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct IdmState {
    version: u32,
    url: String,
    total: u64,
    #[serde(default)]
    etag: String,
    #[serde(default)]
    last_modified: String,
    #[serde(default)]
    segments: Vec<IdmSegment>,
    #[serde(default)]
    single_written: u64,
}

struct ProbeInfo {
    total: u64,
    ranges: bool,
    etag: String,
    last_modified: String,
    filename: String,
}

fn header_text(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// 解析 Content-Range 的总长与起始偏移（`bytes 0-0/12345` / `bytes */12345`）。
pub fn parse_content_range(value: &str) -> Option<(Option<u64>, Option<u64>)> {
    let text = value.trim().strip_prefix("bytes")?.trim();
    if let Some(rest) = text.strip_prefix('*') {
        let total = rest.trim().strip_prefix('/')?.trim().parse::<u64>().ok();
        return Some((None, total));
    }
    let (range, total) = text.split_once('/')?;
    let start = range.split('-').next()?.trim().parse::<u64>().ok();
    let total = total.trim().parse::<u64>().ok();
    Some((start, total))
}

/// 从 Content-Disposition 提取文件名（优先 RFC 5987 `filename*`，再 `filename=`）。
pub fn filename_from_content_disposition(value: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    for part in value.split(';') {
        let part = part.trim();
        if part.len() >= 10 && part[..10].eq_ignore_ascii_case("filename*=") {
            let raw = part[10..].trim().trim_matches('"');
            let encoded = raw.split("''").nth(1).unwrap_or(raw);
            let decoded = percent_encoding::percent_decode_str(encoded)
                .decode_utf8_lossy()
                .to_string();
            let cleaned = super::sanitize_ef2_filename(&decoded);
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        } else if part.len() >= 9 && part[..9].eq_ignore_ascii_case("filename=") {
            let raw = part[9..].trim().trim_matches('"');
            let cleaned = super::sanitize_ef2_filename(raw);
            if !cleaned.is_empty() {
                fallback = Some(cleaned);
            }
        }
    }
    fallback
}

fn filename_from_url(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return String::new();
    };
    let last = parsed
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or("");
    let decoded = percent_encoding::percent_decode_str(last)
        .decode_utf8_lossy()
        .to_string();
    super::sanitize_ef2_filename(&decoded)
}

fn request_headers(spec: &IdmTaskSpec, config: &IdmConfig) -> BTreeMap<String, String> {
    let mut headers = spec.headers.clone();
    let has = |headers: &BTreeMap<String, String>, name: &str| {
        headers.keys().any(|key| key.eq_ignore_ascii_case(name))
    };
    if !has(&headers, "User-Agent") {
        let ua = if config.user_agent.trim().is_empty() {
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) IDM/6.42"
        } else {
            &config.user_agent
        };
        headers.insert("User-Agent".into(), ua.to_string());
    }
    if !spec.cookies.is_empty() && !has(&headers, "Cookie") {
        headers.insert("Cookie".into(), spec.cookies.clone());
    }
    if config.send_referrer && !spec.referrer.is_empty() && !has(&headers, "Referer") {
        headers.insert("Referer".into(), spec.referrer.clone());
    }
    if !has(&headers, "Accept") {
        headers.insert("Accept".into(), "*/*".into());
    }
    if !has(&headers, "Accept-Encoding") {
        headers.insert("Accept-Encoding".into(), "identity".into());
    }
    headers
}

fn build_client(config: &IdmConfig, headers: &BTreeMap<String, String>) -> Client {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(180))
        .connect_timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(10));
    if let Some(value) = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("User-Agent"))
        .map(|(_, value)| value)
    {
        if let Ok(value) = HeaderValue::from_str(value) {
            builder = builder.user_agent(value);
        }
    }
    builder.build().unwrap_or_else(|_| Client::new())
}

fn apply_headers(
    mut request: reqwest::blocking::RequestBuilder,
    headers: &BTreeMap<String, String>,
    skip: &[&str],
) -> reqwest::blocking::RequestBuilder {
    for (name, value) in headers {
        if skip.iter().any(|item| name.eq_ignore_ascii_case(item)) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            request = request.header(name, value);
        }
    }
    request
}

fn describe_status(status: StatusCode) -> String {
    match status.as_u16() {
        400 => "请求无效 (400)".into(),
        401 => "需要登录认证 (401)".into(),
        403 => "没有权限访问 (403)".into(),
        404 => "文件不存在 (404)".into(),
        405 => "服务器不支持该请求方式 (405)".into(),
        429 => "请求过于频繁 (429)".into(),
        500..=599 => format!("服务器错误 ({}）", status.as_u16()),
        other => format!("HTTP 错误 ({other})"),
    }
}

fn probe(
    client: &Client,
    spec: &IdmTaskSpec,
    headers: &BTreeMap<String, String>,
) -> Result<ProbeInfo, String> {
    let url = spec.url.as_str();
    let mut info = ProbeInfo {
        total: 0,
        ranges: false,
        etag: String::new(),
        last_modified: String::new(),
        filename: String::new(),
    };

    let head = apply_headers(client.head(url), headers, &["Range", "Accept-Encoding"])
        .header("Accept-Encoding", "identity")
        .send();
    let mut need_get = true;
    if let Ok(response) = head {
        let status = response.status();
        if status.is_success() {
            let h = response.headers();
            info.etag = header_text(h, "etag");
            info.last_modified = header_text(h, "last-modified");
            let disposition = header_text(h, "content-disposition");
            if !disposition.is_empty() {
                info.filename = filename_from_content_disposition(&disposition).unwrap_or_default();
            }
            if let Some(length) = response.content_length() {
                info.total = length;
            }
            info.ranges = header_text(h, "accept-ranges").eq_ignore_ascii_case("bytes");
            // HEAD 未明确声明 Accept-Ranges 时，用 bytes=0-0 实测是否支持断点续传。
            need_get = info.total == 0 || !info.ranges;
        } else if matches!(status.as_u16(), 404 | 401 | 403 | 410) {
            return Err(describe_status(status));
        }
    }
    if need_get {
        let response = apply_headers(client.get(url), headers, &["Range", "Accept-Encoding"])
            .header("Accept-Encoding", "identity")
            .header("Range", "bytes=0-0")
            .send()
            .map_err(|error| format!("网络连接失败：{error}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(describe_status(status));
        }
        let h = response.headers();
        if info.etag.is_empty() {
            info.etag = header_text(h, "etag");
        }
        if info.last_modified.is_empty() {
            info.last_modified = header_text(h, "last-modified");
        }
        if info.filename.is_empty() {
            let disposition = header_text(h, "content-disposition");
            if !disposition.is_empty() {
                info.filename = filename_from_content_disposition(&disposition).unwrap_or_default();
            }
        }
        if status == StatusCode::PARTIAL_CONTENT {
            if let Some((_, total)) = parse_content_range(&header_text(h, "content-range")) {
                if let Some(total) = total {
                    info.total = total;
                }
            }
            info.ranges = true;
        } else {
            // 200：服务器忽略了 Range，按单流下载；总长优先 Content-Length。
            info.ranges = false;
            if let Some(length) = response.content_length() {
                if info.total == 0 {
                    info.total = length;
                }
            }
        }
    }
    if info.filename.is_empty() {
        info.filename = filename_from_url(url);
    }
    Ok(info)
}

fn state_paths(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    let safe = super::sanitize_ef2_filename(name);
    (
        dir.join(format!(".{safe}.idm.part")),
        dir.join(format!(".{safe}.idm.state.json")),
    )
}

fn load_state(path: &Path, url: &str) -> Option<IdmState> {
    let text = std::fs::read_to_string(path).ok()?;
    let state: IdmState = serde_json::from_str(&text).ok()?;
    if state.version != STATE_VERSION || state.url != url {
        return None;
    }
    Some(state)
}

fn save_state(path: &Path, state: &IdmState) {
    let temp = path.with_extension("json.tmp");
    if let Ok(text) = serde_json::to_string(state) {
        if std::fs::write(&temp, text).is_ok() {
            let _ = std::fs::rename(&temp, path);
        }
    }
}

fn init_segments(total: u64, conns: u16) -> Vec<IdmSegment> {
    let count = if total < MIN_SEGMENT_SIZE {
        1
    } else {
        ((total / MIN_SEGMENT_SIZE) as usize).clamp(1, conns.max(1) as usize)
    };
    let mut segments = Vec::with_capacity(count);
    let chunk = total / count as u64;
    let mut start = 0u64;
    for index in 0..count {
        let end = if index == count - 1 {
            total.saturating_sub(1)
        } else if index == 0 {
            let e = chunk.max(1) - 1;
            e
        } else {
            start + chunk.max(1) - 1
        };
        let end = end.min(total.saturating_sub(1));
        if start > end {
            break;
        }
        segments.push(IdmSegment {
            start,
            end,
            written: 0,
            done: false,
        });
        start = end + 1;
        if start >= total {
            break;
        }
    }
    if segments.is_empty() {
        segments.push(IdmSegment {
            start: 0,
            end: total.saturating_sub(1),
            written: 0,
            done: false,
        });
    }
    segments
}

fn mirror_segments(t: &Task, segments: &[IdmSegment], active_workers: usize) {
    let mut out = Vec::with_capacity(segments.len());
    for (index, seg) in segments.iter().enumerate() {
        out.push(Seg {
            start: seg.start,
            end: seg.end + 1,
            written: seg.written,
            owner: if seg.done {
                0
            } else {
                (index % active_workers.max(1) + 1) as u16
            },
            done: seg.done,
        });
    }
    *t.segs.lock().unwrap_or_else(|e| e.into_inner()) = out;
}

fn if_range_validator(info: &ProbeInfo) -> Option<String> {
    if !info.etag.is_empty() {
        Some(info.etag.clone())
    } else if !info.last_modified.is_empty() {
        Some(info.last_modified.clone())
    } else {
        None
    }
}

fn write_at(file: &File, offset: u64, buf: &[u8]) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_write(buf, offset)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let mut cloned = file.try_clone()?;
        cloned.seek(SeekFrom::Start(offset))?;
        cloned.write(buf)
    }
}

struct RunControl {
    paused: AtomicBool,
    stopped: AtomicBool,
    fallback: AtomicBool,
    error: Mutex<Option<String>>,
}

impl RunControl {
    fn cancelled(&self, t: &Task) -> bool {
        self.stopped.load(Ordering::Relaxed)
            || self.paused.load(Ordering::Relaxed)
            || self.fallback.load(Ordering::Relaxed)
            || t.stop.load(Ordering::Relaxed)
            || t.pause.load(Ordering::Relaxed)
    }
}

/// 单线程/单流下载（Range 被忽略或总长未知）。`part` 文件按 `done` 追加。
fn run_single_stream(
    client: &Client,
    spec: &IdmTaskSpec,
    headers: &BTreeMap<String, String>,
    info: &ProbeInfo,
    part_path: &Path,
    state_path: &Path,
    t: &Arc<Task>,
    control: &RunControl,
    start_written: u64,
) -> Result<u64, String> {
    let mut written = start_written;
    let mut total = info.total;
    let max_attempts = current_idm_config().retry_count.max(1) + 1;
    let mut attempt = 0u32;
    loop {
        if control.cancelled(t) {
            return Ok(written);
        }
        attempt += 1;
        let mut request = apply_headers(
            client.get(&spec.url),
            headers,
            &["Range", "Accept-Encoding"],
        )
        .header("Accept-Encoding", "identity");
        if written > 0 {
            request = request.header("Range", format!("bytes={written}-"));
            if let Some(validator) = if_range_validator(info) {
                request = request.header("If-Range", validator);
            }
        }
        let response_result = request.send();
        let response: Response = match response_result {
            Ok(response) => response,
            Err(error) => {
                if attempt >= max_attempts {
                    return Err(format!("网络连接失败：{error}"));
                }
                thread::sleep(Duration::from_millis(250 * attempt as u64));
                continue;
            }
        };
        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE
            && written > 0
            && total > 0
            && written >= total
        {
            t.total.store(total, Ordering::Relaxed);
            t.done.store(total, Ordering::Relaxed);
            return Ok(total);
        }
        if status == StatusCode::PARTIAL_CONTENT {
            if let Some((start, range_total)) =
                parse_content_range(&header_text(response.headers(), "content-range"))
            {
                if let Some(start) = start {
                    if start != written {
                        // 服务器返回的起点不一致，退回从头写入。
                        written = 0;
                    }
                }
                if let Some(range_total) = range_total {
                    if total == 0 {
                        total = range_total;
                        t.total.store(total, Ordering::Relaxed);
                    }
                }
            }
        } else if status.is_success() {
            // 服务器忽略了 Range 或首次请求：整体重下。
            if written > 0 {
                written = 0;
                t.done.store(0, Ordering::Relaxed);
            }
            if let Some(length) = response.content_length() {
                if total == 0 {
                    total = length;
                    t.total.store(total, Ordering::Relaxed);
                }
            }
        } else if status == StatusCode::TOO_MANY_REQUESTS && attempt < max_attempts {
            thread::sleep(Duration::from_secs(2));
            continue;
        } else {
            return Err(describe_status(status));
        }

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(part_path)
            .map_err(|error| format!("无法打开临时文件：{error}"))?;
        file.set_len(written).map_err(|error| error.to_string())?;
        file.seek(SeekFrom::Start(written))
            .map_err(|error| error.to_string())?;
        let mut reader = response;
        let mut buffer = vec![0u8; IO_CHUNK];
        let mut retry = false;
        loop {
            if control.cancelled(t) {
                drop(file);
                save_single_state(spec, info, total, written, state_path);
                return Ok(written);
            }
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    file.write_all(&buffer[..count])
                        .map_err(|error| format!("写入下载文件失败：{error}"))?;
                    written += count as u64;
                    t.done.fetch_add(count as u64, Ordering::Relaxed);
                    if total > 0 && written > total {
                        written = total;
                    }
                }
                Err(error) => {
                    if attempt >= max_attempts {
                        drop(file);
                        save_single_state(spec, info, total, written, state_path);
                        return Err(format!("读取网络数据失败：{error}"));
                    }
                    retry = true;
                    thread::sleep(Duration::from_millis(250 * attempt as u64));
                    break;
                }
            }
        }
        if retry {
            continue;
        }
        if total == 0 {
            total = written;
            t.total.store(total, Ordering::Relaxed);
        }
        save_single_state(spec, info, total, written, state_path);
        if total == 0 || written >= total {
            return Ok(written);
        }
        return Err("连接提前结束（文件未下载完整）".into());
    }
}

fn save_single_state(
    spec: &IdmTaskSpec,
    info: &ProbeInfo,
    total: u64,
    written: u64,
    state_path: &Path,
) {
    let state = IdmState {
        version: STATE_VERSION,
        url: spec.url.clone(),
        total,
        etag: info.etag.clone(),
        last_modified: info.last_modified.clone(),
        segments: Vec::new(),
        single_written: written,
    };
    save_state(state_path, &state);
}

/// 执行一个 IDM 兼容任务；状态与进度写回统一 `Task`。
pub fn run_idm_task(eng: Arc<Engine>, t: Arc<Task>) {
    let config = current_idm_config();
    let options_text = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let mut spec = parse_idm_task_options(&options_text).unwrap_or_default();
    spec.url = t.url.clone();
    if spec.filename.is_empty() || t.name != spec.filename {
        // 任务表 name 始终优先（用户重命名/查重后的名称）。
        spec.filename = t.name.clone();
    }
    let headers = request_headers(&spec, &config);
    let client = build_client(&config, &headers);
    let info = match probe(&client, &spec, &headers) {
        Ok(info) => info,
        Err(error) => {
            *t.error.lock().unwrap_or_else(|e| e.into_inner()) = error;
            t.status.store(4, Ordering::Relaxed);
            t.speed.store(0, Ordering::Relaxed);
            eng.save(&t);
            return;
        }
    };

    let name = if t.name.trim().is_empty() {
        if info.filename.is_empty() {
            fail(&eng, &t, "无法确定文件名");
            return;
        }
        t.set_output_name(info.filename.clone());
        info.filename.clone()
    } else {
        t.name.clone()
    };
    let dir = PathBuf::from(&t.dir);
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return fail(&eng, &t, format!("无法创建下载目录：{error}"));
    }
    let final_path = dir.join(super::sanitize_ef2_filename(&name));
    let (part_path, state_path) = state_paths(&dir, &name);

    let mut resumed: Option<IdmState> = None;
    if config.resume_support && part_path.exists() {
        if let Some(state) = load_state(&state_path, &spec.url) {
            let old_total_matches = state.total == info.total || info.total == 0;
            let validator_matches =
                (state.etag.is_empty() || info.etag.is_empty() || state.etag == info.etag)
                    && (state.last_modified.is_empty()
                        || info.last_modified.is_empty()
                        || state.last_modified == info.last_modified);
            if old_total_matches && validator_matches {
                resumed = Some(state);
            }
        }
    }
    if resumed.is_none() {
        let _ = std::fs::remove_file(&part_path);
        let _ = std::fs::remove_file(&state_path);
    }

    t.total.store(info.total, Ordering::Relaxed);
    t.error.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let control = RunControl {
        paused: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
        fallback: AtomicBool::new(false),
        error: Mutex::new(None),
    };

    let use_segments = info.ranges && info.total >= 2 && !spec.url.starts_with("magnet:");
    if !use_segments {
        // 单流或小文件：恢复已写字节并继续。
        let start_written = resumed
            .as_ref()
            .map(|state| {
                state
                    .single_written
                    .min(info.total.max(state.single_written))
            })
            .unwrap_or(0);
        let start_done = if info.total > 0 {
            start_written.min(info.total)
        } else {
            start_written
        };
        t.done.store(start_done, Ordering::Relaxed);
        let result = run_single_stream(
            &client,
            &spec,
            &headers,
            &info,
            &part_path,
            &state_path,
            &t,
            &control,
            start_done,
        );
        finalize(
            &eng,
            &t,
            result,
            &part_path,
            &final_path,
            &state_path,
            &control,
        );
        return;
    }

    // 分段模式：恢复或初始化分段表。
    let mut segments = resumed
        .as_ref()
        .filter(|state| !state.segments.is_empty() && state.total == info.total)
        .map(|state| state.segments.clone())
        .unwrap_or_else(|| init_segments(info.total, t.conns.min(config.max_connections)));
    // 完成字节累计。
    let mut initial_done: u64 = segments.iter().map(|seg| seg.written).sum();
    if let Ok(metadata) = std::fs::metadata(&part_path) {
        if metadata.len() < info.total {
            // 临时文件比预期短：回退到从头开始。
            segments = init_segments(info.total, t.conns.min(config.max_connections));
            initial_done = 0;
            let _ = std::fs::remove_file(&part_path);
        }
    } else {
        segments = init_segments(info.total, t.conns.min(config.max_connections));
        initial_done = 0;
    }
    if let Ok(file) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&part_path)
    {
        let _ = file.set_len(info.total);
    } else {
        fail(&eng, &t, "无法预分配临时文件");
        return;
    }
    t.done.store(initial_done, Ordering::Relaxed);
    mirror_segments(&t, &segments, t.conns as usize);

    let segments = Arc::new(Mutex::new(segments));
    let next_index = Arc::new(AtomicU64::new(0));
    let active_workers = (t.conns.min(config.max_connections).max(1)) as usize;
    let worker_count = active_workers.min(segments.lock().unwrap().len());
    let concurrency = active_workers;
    let max_attempts = config.retry_count.saturating_add(1);

    thread::scope(|scope| {
        for _ in 0..worker_count.max(1) {
            let client = client.clone();
            let spec = &spec;
            let headers = &headers;
            let info = &info;
            let part_path = &part_path;
            let t = &t;
            let control = &control;
            let segments = &segments;
            let next_index = &next_index;
            scope.spawn(move || {
                let mut file = match OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .open(part_path)
                {
                    Ok(file) => file,
                    Err(error) => {
                        *control.error.lock().unwrap() = Some(format!("无法打开临时文件：{error}"));
                        control.fallback.store(false, Ordering::Relaxed);
                        control.stopped.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                loop {
                    if control.cancelled(t) {
                        return;
                    }
                    let index = next_index.fetch_add(1, Ordering::Relaxed) as usize;
                    if index >= segments.lock().unwrap().len() {
                        return;
                    }
                    let (start, end, already_written) = {
                        let table = segments.lock().unwrap();
                        let seg = &table[index];
                        if seg.done {
                            continue;
                        }
                        (seg.start, seg.end, seg.written)
                    };
                    let mut offset = start + already_written;
                    if offset > end {
                        let mut table = segments.lock().unwrap();
                        table[index].done = true;
                        continue;
                    }
                    let mut attempt = 0u32;
                    let mut segment_ok = false;
                    while offset <= end && !control.cancelled(t) {
                        attempt += 1;
                        let range_end = end;
                        let mut request = apply_headers(
                            client.get(&spec.url),
                            headers,
                            &["Range", "Accept-Encoding", "If-Range"],
                        )
                        .header("Accept-Encoding", "identity")
                        .header("Range", format!("bytes={offset}-{range_end}"));
                        if offset > start {
                            if let Some(validator) = if_range_validator(info) {
                                request = request.header("If-Range", validator);
                            }
                        }
                        let response = match request.send() {
                            Ok(response) => response,
                            Err(error) => {
                                if attempt >= max_attempts {
                                    *control.error.lock().unwrap() =
                                        Some(format!("网络连接失败：{error}"));
                                    return;
                                }
                                thread::sleep(Duration::from_millis(250 * attempt as u64));
                                continue;
                            }
                        };
                        let status = response.status();
                        if status == StatusCode::OK {
                            // 服务器忽略 Range：交给单流分支重新从头下载。
                            control.fallback.store(true, Ordering::Relaxed);
                            return;
                        }
                        if status == StatusCode::RANGE_NOT_SATISFIABLE {
                            // 请求区间已经下载完或临时文件长度异常，结束本分段。
                            segment_ok = true;
                            break;
                        }
                        if !status.is_success() {
                            if status == StatusCode::TOO_MANY_REQUESTS && attempt < max_attempts {
                                thread::sleep(Duration::from_secs(1));
                                continue;
                            }
                            *control.error.lock().unwrap() = Some(describe_status(status));
                            return;
                        }
                        if let Some((range_start, _)) =
                            parse_content_range(&header_text(response.headers(), "content-range"))
                        {
                            if let Some(range_start) = range_start {
                                if range_start != offset {
                                    *control.error.lock().unwrap() =
                                        Some("服务器返回的 Content-Range 起点不匹配".into());
                                    return;
                                }
                            }
                        } else if status == StatusCode::PARTIAL_CONTENT {
                            *control.error.lock().unwrap() =
                                Some("服务器 206 响应缺少 Content-Range".into());
                            return;
                        }
                        let mut reader = response;
                        let mut buffer = vec![0u8; IO_CHUNK];
                        let mut need_retry = false;
                        while offset <= end {
                            if control.cancelled(t) {
                                return;
                            }
                            let want = ((end - offset + 1) as usize).min(buffer.len());
                            match reader.read(&mut buffer[..want]) {
                                Ok(0) => {
                                    if offset <= end {
                                        if attempt >= max_attempts {
                                            *control.error.lock().unwrap() =
                                                Some("连接提前结束（文件未下载完整）".into());
                                            return;
                                        }
                                        need_retry = true;
                                    }
                                    break;
                                }
                                Ok(count) => {
                                    if let Err(error) = write_at(&file, offset, &buffer[..count]) {
                                        *control.error.lock().unwrap() =
                                            Some(format!("写入下载文件失败：{error}"));
                                        return;
                                    }
                                    offset += count as u64;
                                    {
                                        let mut table = segments.lock().unwrap();
                                        let seg = &mut table[index];
                                        seg.written = offset - seg.start;
                                    }
                                    t.done.fetch_add(count as u64, Ordering::Relaxed);
                                }
                                Err(_) => {
                                    if attempt >= max_attempts {
                                        *control.error.lock().unwrap() =
                                            Some("读取网络数据失败".into());
                                        return;
                                    }
                                    need_retry = true;
                                    break;
                                }
                            }
                        }
                        if need_retry {
                            thread::sleep(Duration::from_millis(250 * attempt as u64));
                            continue;
                        }
                        if offset > end {
                            segment_ok = true;
                            break;
                        }
                    }
                    if segment_ok {
                        let mut table = segments.lock().unwrap();
                        table[index].done = true;
                        table[index].written = end - start + 1;
                    }
                }
            });
        }
        // 主线程：进度镜像、状态持久化、速度计算。
        let mut last_done = initial_done;
        let mut last_at = Instant::now();
        let mut last_save = Instant::now();
        loop {
            let finished =
                next_index.load(Ordering::Relaxed) as usize >= segments.lock().unwrap().len() && {
                    // 最后一个分段可能仍在写，检查所有 done 或控制标志。
                    let table = segments.lock().unwrap();
                    table.iter().all(|seg| seg.done)
                };
            let paused = t.pause.load(Ordering::Relaxed) || control.paused.load(Ordering::Relaxed);
            let stopped = t.stop.load(Ordering::Relaxed) || control.stopped.load(Ordering::Relaxed);
            let failed = control.error.lock().unwrap().is_some();
            let fallback = control.fallback.load(Ordering::Relaxed);
            let now = Instant::now();
            let elapsed = now.duration_since(last_at).as_secs_f64();
            if elapsed >= 0.4 {
                let done = t.done.load(Ordering::Relaxed);
                let speed = if done >= last_done {
                    ((done - last_done) as f64 / elapsed) as u64
                } else {
                    0
                };
                t.speed.store(speed, Ordering::Relaxed);
                last_done = done;
                last_at = now;
                mirror_segments(&t, &segments.lock().unwrap(), concurrency as usize);
            }
            if last_save.elapsed() >= Duration::from_millis(800)
                || finished
                || pause_flag(&t, &control)
                || stopped
                || failed
                || fallback
            {
                let table = segments.lock().unwrap().clone();
                let state = IdmState {
                    version: STATE_VERSION,
                    url: spec.url.clone(),
                    total: info.total,
                    etag: info.etag.clone(),
                    last_modified: info.last_modified.clone(),
                    segments: table,
                    single_written: 0,
                };
                save_state(&state_path, &state);
                last_save = now;
            }
            if finished || paused || stopped || failed || fallback {
                if paused {
                    control.paused.store(true, Ordering::Relaxed);
                } else if stopped {
                    control.stopped.store(true, Ordering::Relaxed);
                }
                break;
            }
            thread::sleep(Duration::from_millis(60));
        }
        // 等待工作线程感知取消并退出（作用域结尾会 join）。
    });

    if control.fallback.load(Ordering::Relaxed)
        && !t.pause.load(Ordering::Relaxed)
        && !t.stop.load(Ordering::Relaxed)
    {
        // Range 被服务器忽略：清理后单流从头下载。
        t.done.store(0, Ordering::Relaxed);
        let reset = RunControl {
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            fallback: AtomicBool::new(false),
            error: Mutex::new(None),
        };
        let result = run_single_stream(
            &client,
            &spec,
            &headers,
            &ProbeInfo {
                total: if info.total > 0 { info.total } else { 0 },
                ranges: false,
                ..info
            },
            &part_path,
            &state_path,
            &t,
            &reset,
            0,
        );
        finalize(
            &eng,
            &t,
            result,
            &part_path,
            &final_path,
            &state_path,
            &reset,
        );
        return;
    }

    let error = control.error.lock().unwrap().clone();
    let result = if let Some(error) = error {
        Err(error)
    } else if t.pause.load(Ordering::Relaxed) || control.paused.load(Ordering::Relaxed) {
        t.speed.store(0, Ordering::Relaxed);
        t.status.store(2, Ordering::Relaxed);
        eng.save(&t);
        return;
    } else if t.stop.load(Ordering::Relaxed) || control.stopped.load(Ordering::Relaxed) {
        t.speed.store(0, Ordering::Relaxed);
        t.status.store(5, Ordering::Relaxed);
        eng.save(&t);
        return;
    } else {
        let done = t.done.load(Ordering::Relaxed);
        if info.total == 0 || done >= info.total {
            Ok(done)
        } else {
            Err("连接提前结束（文件未下载完整）".into())
        }
    };
    finalize(
        &eng,
        &t,
        result,
        &part_path,
        &final_path,
        &state_path,
        &control,
    );
}

fn pause_flag(t: &Task, control: &RunControl) -> bool {
    t.pause.load(Ordering::Relaxed) || control.paused.load(Ordering::Relaxed)
}

fn finalize(
    eng: &Arc<Engine>,
    t: &Arc<Task>,
    result: Result<u64, String>,
    part_path: &Path,
    final_path: &Path,
    state_path: &Path,
    control: &RunControl,
) {
    t.speed.store(0, Ordering::Relaxed);
    if t.stop.load(Ordering::Relaxed) || control.stopped.load(Ordering::Relaxed) {
        t.status.store(5, Ordering::Relaxed);
        eng.save(t);
        return;
    }
    if t.pause.load(Ordering::Relaxed) || control.paused.load(Ordering::Relaxed) {
        t.status.store(2, Ordering::Relaxed);
        eng.save(t);
        return;
    }
    match result {
        Ok(done) => {
            if t.total.load(Ordering::Relaxed) == 0 {
                t.total.store(done, Ordering::Relaxed);
            }
            t.done.store(done, Ordering::Relaxed);
            // 发布：先尽量删除同名旧文件再 rename；跨盘/占用时复制回退。
            if final_path.exists() {
                let _ = std::fs::remove_file(final_path);
            }
            let renamed = std::fs::rename(part_path, final_path).is_ok();
            if !renamed {
                if let Err(error) = std::fs::copy(part_path, final_path) {
                    let _ = std::fs::remove_file(state_path);
                    fail(eng, t, format!("发布下载文件失败：{error}"));
                    return;
                }
                let _ = std::fs::remove_file(part_path);
            }
            let _ = std::fs::remove_file(state_path);
            t.status.store(3, Ordering::Relaxed);
            eng.save(t);
        }
        Err(error) => {
            fail(eng, t, error);
        }
    }
}

fn fail(eng: &Arc<Engine>, t: &Arc<Task>, message: impl Into<String>) {
    *t.error.lock().unwrap_or_else(|e| e.into_inner()) = message.into();
    t.status.store(4, Ordering::Relaxed);
    t.speed.store(0, Ordering::Relaxed);
    eng.save(t);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_range_and_disposition() {
        assert_eq!(
            parse_content_range("bytes 0-0/12345"),
            Some((Some(0), Some(12345)))
        );
        assert_eq!(
            parse_content_range("bytes 100-199/500"),
            Some((Some(100), Some(500)))
        );
        assert_eq!(parse_content_range("bytes */500"), Some((None, Some(500))));
        assert!(parse_content_range("bad").is_none());
        assert_eq!(
            filename_from_content_disposition(
                "attachment; filename=\"a.zip\"; filename*=UTF-8''%E4%B8%AD%E6%96%87.zip"
            ),
            Some("中文.zip".into())
        );
        assert_eq!(
            filename_from_content_disposition("attachment; filename=..\\..\\evil.exe"),
            Some("evil.exe".into())
        );
    }

    #[test]
    fn segment_allocation_covers_full_range() {
        let segs = init_segments(10 * 1024 * 1024, 4);
        assert_eq!(segs.len(), 4);
        assert_eq!(segs.first().unwrap().start, 0);
        assert_eq!(segs.last().unwrap().end, 10 * 1024 * 1024 - 1);
        for pair in segs.windows(2) {
            assert_eq!(pair[0].end + 1, pair[1].start);
        }
        let single = init_segments(1000, 32);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].end, 999);
    }

    fn spawn_test_server(
        payload: Vec<u8>,
        support_range: bool,
    ) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
        use std::io::Write as _;
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let data = Arc::new(payload);
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let data = data.clone();
                        thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut request = Vec::new();
                            let mut buf = [0u8; 4096];
                            loop {
                                match stream.read(&mut buf) {
                                    Ok(0) => return,
                                    Ok(n) => {
                                        request.extend_from_slice(&buf[..n]);
                                        if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                            break;
                                        }
                                    }
                                    Err(_) => return,
                                }
                            }
                            let text = String::from_utf8_lossy(&request);
                            let first = text.lines().next().unwrap_or("").to_string();
                            let is_head = first.starts_with("HEAD ");
                            let range = text.lines().find_map(|line| {
                                let lower = line.to_ascii_lowercase();
                                lower
                                    .strip_prefix("range:")
                                    .map(|value| value.trim().to_string())
                            });
                            let total = data.len();
                            let mut status = "200 OK";
                            let mut headers = String::new();
                            let mut body: &[u8] = if is_head { &[] } else { &data[..] };
                            if support_range && !is_head {
                                headers.push_str("Accept-Ranges: bytes\r\n");
                            }
                            if support_range && !is_head {
                                if let Some(range) = range.as_deref() {
                                    if let Some(spec) = range.strip_prefix("bytes=") {
                                        let (start_text, end_text) =
                                            spec.split_once('-').unwrap_or((spec, ""));
                                        let start = start_text.trim().parse::<usize>().unwrap_or(0);
                                        if start >= total {
                                            let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                            let _ = stream.write_all(resp.as_bytes());
                                            let _ = stream.flush();
                                            return;
                                        }
                                        let end = if end_text.trim().is_empty() {
                                            total - 1
                                        } else {
                                            end_text
                                                .trim()
                                                .parse::<usize>()
                                                .unwrap_or(total - 1)
                                                .min(total - 1)
                                        };
                                        status = "206 Partial Content";
                                        headers.push_str(&format!(
                                            "Content-Range: bytes {start}-{end}/{total}\r\n"
                                        ));
                                        body = &data[start..=end];
                                    }
                                }
                            }
                            headers.push_str(&format!("Content-Length: {}\r\n", body.len()));
                            headers.push_str("Content-Type: application/octet-stream\r\n");
                            headers.push_str(
                                "Content-Disposition: attachment; filename=\"server-name.dat\"\r\n",
                            );
                            headers.push_str("ETag: \"test-etag\"\r\n");
                            headers.push_str("Connection: close\r\n");
                            let response = format!("HTTP/1.1 {status}\r\n{headers}\r\n");
                            let _ = stream.write_all(response.as_bytes());
                            if !is_head {
                                let _ = stream.write_all(body);
                            }
                            let _ = stream.flush();
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}/file.dat"), stop, handle)
    }

    fn run_task_against_server(support_range: bool, name: &str) -> (Vec<u8>, Vec<u8>, u8, String) {
        let payload: Vec<u8> = (0..1_100_000usize)
            .map(|index| ((index * 31 + 7) % 251) as u8)
            .collect();
        let (url, stop, handle) = spawn_test_server(payload.clone(), support_range);
        let root = std::env::temp_dir().join(format!(
            "qwget-idm-exec-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("tasks.db");
        let engine = Engine::open(db.to_str().unwrap(), root.to_str().unwrap()).unwrap();
        let id = engine.add(&url, root.to_str().unwrap(), name, 4, "http", "idm");
        engine.set_task_options(
            id,
            &format!(
                "{{\"idm\":{{\"url\":\"{url}\",\"filename\":\"{name}\",\"directory\":\"{}\"}}}}",
                root.to_string_lossy().replace('\\', "/")
            ),
        );
        let task = engine.tasks.lock().unwrap().get(&id).cloned().unwrap();
        task.status.store(1, Ordering::Relaxed);
        run_idm_task(engine.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        let error = task.error.lock().unwrap().clone();
        let actual = std::fs::read(root.join(name)).unwrap_or_default();
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&root);
        (payload, actual, status, error)
    }

    #[test]
    fn downloads_multiconnection_range_and_verifies_content() {
        let (expected, actual, status, error) = run_task_against_server(true, "multi.dat");
        assert_eq!(status, 3, "error={error}");
        assert_eq!(actual.len(), expected.len());
        assert!(actual == expected, "多连接分段拼接内容不一致");
    }

    #[test]
    fn falls_back_to_single_stream_when_server_ignores_range() {
        let (expected, actual, status, error) = run_task_against_server(false, "single.dat");
        assert_eq!(status, 3, "error={error}");
        assert!(actual == expected, "单流回退内容不一致");
    }
}
