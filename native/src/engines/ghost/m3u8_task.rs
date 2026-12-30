//! 上游 `features/m3u8_pack/task.py` 的逐行移植。
//!
//! 阻塞子进程替代 asyncio 子进程；纯解析/命令构建/进度解析/字幕裁切与上游保持同一语义。
//! 已在 `run_main_step` / `run_subtitle_step` 接入 `m3u8_proxy` 与阻塞子进程执行。

use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use super::ffmpeg_container::build_time_suffix;
use super::filesystem::{delete_placeholder, split_stem_ext, to_safe_filename};
use super::m3u8_config::M3U8Config;
use super::m3u8_manifest::{eq_selector, DrmInfo, MediaTrack};
use super::task::{TaskError, TaskStatus};

pub const MANIFEST_SUFFIXES: &[&str] = &[".m3u8", ".m3u", ".mpd", ".ismc"];
pub const IGNORED_OUTPUT_SUFFIXES: &[&str] = &[".json", ".txt", ".log", ".tmp", ".ghd"];
pub const MUX_FORMATS: &[(&str, &str)] = &[
    ("mp4", "mp4"),
    ("m4a", "mp4"),
    ("mkv", "mkv"),
    ("mka", "mkv"),
    ("ts", "ts"),
];
pub const OUTPUT_STEM: &str = "output";

static VOD_PROGRESS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(\d+)/(\d+)\s+(\d+\.\d+)%\s+(?:(?:(\d+\.\d+)(KB|MB|GB|B)/(\d+\.\d+)(KB|MB|GB|B))|-)?\s*(\d+\.\d+)(GBps|MBps|KBps|Bps)",
    )
    .unwrap()
});
const DURATION_PART: &str = r"(?:\d{2}h)?\d{2}m\d{2}s";
const SPEED_PART: &str = r"(\d+\.\d+)(GBps|MBps|KBps|Bps)";
static LIVE_PROGRESS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"({DURATION_PART})/({DURATION_PART})\s+\d+/\d+\s+(Recording|Waiting)\s+(\d+)%\s+(-|{SPEED_PART})"
    ))
    .unwrap()
});
static LIVE_RECORD_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"({DURATION_PART})/({DURATION_PART})\s+\d+\.\d+(?:KB|MB|GB|B)\s+\d+/\d+\s+(Recording|Waiting)\s+(-|{SPEED_PART})"
    ))
    .unwrap()
});
static TIME_SUFFIX_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\s*\[\d{2,}m\d{2}s-\d{2,}m\d{2}s\](\(\d+\))?$").unwrap());
static LOG_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\d{2}:\d{2}:\d{2}\.\d{3}\s+(INFO|WARN|ERROR)\s*:\s*").unwrap());
static MUX_FAILED_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\d{2}:\d{2}:\d{2}\.\d{3}\s+ERROR\s*:\s*Mux failed").unwrap());
static FAILED_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\d{2}:\d{2}:\d{2}\.\d{3}\s+ERROR\s*:\s*Failed\b").unwrap());
static UNHANDLED_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"Unhandled exception:\s*\S+:\s*(.*)").unwrap());
static SELECTED_MARKER_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(?:Selected streams|已选择的流|已選擇的流)\s*:").unwrap());
static ENCRYPTED_STREAM_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\*(?:CENC|SAMPLE_AES(?:_CTR)?)\b").unwrap());
static DECRYPT_ACTIVITY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(?:Decrypting|解密中|mp4decrypt|shaka-packager)").unwrap());
static CUE_TIME_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^(?P<start>(?:\d{1,2}:)?\d{2}:\d{2}[,.]\d{3})\s*-->\s*(?P<end>(?:\d{1,2}:)?\d{2}:\d{2}[,.]\d{3})(?P<rest>.*)$",
    )
    .unwrap()
});
static VTT_HEADER_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^(?:NOTE|STYLE|REGION)(?:[ \t]|$)").unwrap());
static XML_NS_ATTR_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"\b(?:xmlns(?::[\w.-]+)?|xsi:schemaLocation)\s*=\s*(?:"[^"]*"|'[^']*')"#).unwrap()
});

const ERROR_HINTS: &[(&str, &str)] = &[
    (
        "response status code does not indicate success: 403",
        "服务器拒绝了请求（403），链接可能已失效（{detail}）",
    ),
    (
        "response status code does not indicate success: 404",
        "资源不存在（404），链接可能已失效（{detail}）",
    ),
    (
        "no such host is known",
        "无法解析域名，请检查网络连接（{detail}）",
    ),
    (
        "connection refused",
        "连接被拒绝，请检查网络连接（{detail}）",
    ),
    (
        "proxy connection failed",
        "代理连接失败，请检查代理设置（{detail}）",
    ),
    (
        "the request was canceled due to the configured httpclient.timeout",
        "连接超时，请检查网络连接（{detail}）",
    ),
    ("upstream timeout", "连接超时，请检查网络连接（{detail}）"),
    (
        "the ssl connection could not be established",
        "SSL 连接失败，请检查网络连接（{detail}）",
    ),
    (
        "upstream connection failed",
        "连接失败，请检查网络连接（{detail}）",
    ),
    (
        "response status code does not indicate success:",
        "服务器返回了错误（{detail}）",
    ),
    (
        "notsupportedexception",
        "获取到的内容不是有效的播放列表，链接可能已失效（{detail}）",
    ),
    ("filenotfoundexception", "缺少依赖程序（{detail}）"),
];

fn to_posix_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub fn decrypt_engine_flag(engine: &str) -> &'static str {
    match engine {
        "MP4Decrypt" => "MP4DECRYPT",
        "Shaka Packager" => "SHAKA_PACKAGER",
        _ => "FFMPEG",
    }
}

pub fn strip_xml_namespace_attrs(body: &str) -> String {
    XML_NS_ATTR_RE.replace_all(body, "").into_owned()
}

pub fn to_bool(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

pub fn is_valid_decryption_key(entry: &str) -> bool {
    let text = entry.trim();
    if text.is_empty() {
        return false;
    }
    match text.split_once(':') {
        None => true,
        Some((kid, key)) => !kid.trim().is_empty() && !key.trim().is_empty(),
    }
}

pub fn to_hms(seconds: i64) -> String {
    let total = seconds.max(0);
    let hours = total / 3600;
    let rem = total % 3600;
    let minutes = rem / 60;
    let secs = rem % 60;
    format!("{hours:02}:{minutes:02}:{secs:02}")
}

pub fn to_bytes(value: f64, unit: &str) -> u64 {
    let multiplier: f64 = match unit {
        "GB" | "GBps" => 1024.0 * 1024.0 * 1024.0,
        "MB" | "MBps" => 1024.0 * 1024.0,
        "KB" | "KBps" => 1024.0,
        _ => 1.0,
    };
    (value * multiplier).round() as u64
}

pub fn to_readable_size(size: i64) -> String {
    let mut value = size.max(0) as f64;
    let mut unit = "B";
    for next in ["KB", "MB", "GB", "TB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    if unit == "B" {
        format!("{:.0} B", value)
    } else {
        format!("{value:.2} {unit}")
    }
}

pub fn decode_text(data: &[u8], fallback_encoding: &str) -> String {
    if let Ok(text) = std::str::from_utf8(data) {
        return text.to_string();
    }
    if fallback_encoding.is_empty() || fallback_encoding == "utf-8" {
        return String::from_utf8_lossy(data).into_owned();
    }
    let encoding = match fallback_encoding.to_ascii_lowercase().as_str() {
        "gbk" | "gb18030" | "gb2312" | "oem" => encoding_rs::GBK,
        _ => encoding_rs::UTF_8,
    };
    encoding.decode(data).0.into_owned()
}

fn last_capture<'a>(regex: &'a Regex, text: &'a str) -> Option<regex::Captures<'a>> {
    regex.captures_iter(text).last()
}

pub fn parse_logs(output: &str) -> Vec<(String, String)> {
    let matches: Vec<regex::Captures<'_>> = LOG_RE.captures_iter(output).collect();
    let mut entries = Vec::new();
    for (index, caps) in matches.iter().enumerate() {
        let level = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
        let body_start = caps.get(0).map(|m| m.end()).unwrap_or(0);
        let body_end = matches
            .get(index + 1)
            .and_then(|next| next.get(0))
            .map(|m| m.start())
            .unwrap_or(output.len());
        let body = output[body_start..body_end].trim().to_string();
        if !body.is_empty() {
            entries.push((level, body));
        }
    }
    entries
}

pub fn to_diagnostic_line(raw: &str) -> String {
    let mut text = raw;
    if let Some(cut) = text.find("Unhandled exception:") {
        if cut > 0 {
            text = text[..cut].trim();
        }
    }
    text.lines().next().unwrap_or("").trim().to_string()
}

pub fn parse_diagnostic(output: &str) -> String {
    // 上游 4.7.3：ERROR 优先，其次非 "failed" 的 unhandled exception，
    // 再次 WARN；避免后续无关日志覆盖真正的错误行。
    let mut last_error = String::new();
    let mut last_warn = String::new();
    for (level, body) in parse_logs(output) {
        if level == "ERROR" {
            last_error = body;
        } else if level == "WARN" {
            last_warn = body;
        }
    }
    let detail = to_diagnostic_line(&last_error);
    if !detail.is_empty() {
        return detail;
    }
    let unhandled = UNHANDLED_RE
        .captures(output)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().trim().to_string())
        .unwrap_or_default();
    if !unhandled.is_empty() && unhandled.to_lowercase() != "failed" {
        return unhandled;
    }
    let detail = to_diagnostic_line(&last_warn);
    if !detail.is_empty() {
        return detail;
    }
    unhandled
}

pub fn parse_error(output: &str, returncode: i32, has_decryption_key: bool) -> Option<TaskError> {
    if let Some(mux_failure) = MUX_FAILED_RE.find(output) {
        let entries = parse_logs(&output[..mux_failure.start()]);
        let detail = entries
            .last()
            .map(|(_, body)| body.clone())
            .unwrap_or_default();
        return Some(TaskError::new("合并音视频失败（{detail}）").with_param("detail", detail));
    }
    if let Some(generic_failure) = FAILED_RE.find(output) {
        let detail = parse_diagnostic(&output[..generic_failure.start()]);
        let detail = if detail.is_empty() {
            "N_m3u8DL-RE".to_string()
        } else {
            detail
        };
        return Some(TaskError::new("下载失败（{detail}）").with_param("detail", detail));
    }
    if returncode == 0 {
        if !has_decryption_key {
            if let Some(selected) = SELECTED_MARKER_RE.find(output) {
                let tail = &output[selected.end()..];
                if ENCRYPTED_STREAM_RE.is_match(tail) && !DECRYPT_ACTIVITY_RE.is_match(tail) {
                    return Some(TaskError::new(
                        "流受加密保护，请在编辑任务参数中填写解密密钥后重试",
                    ));
                }
            }
        }
        return None;
    }
    let detail = parse_diagnostic(output);
    let lowered = output.to_lowercase();
    for (needle, message) in ERROR_HINTS {
        if lowered.contains(needle) {
            return Some(TaskError::new(*message).with_param("detail", detail));
        }
    }
    Some(
        TaskError::new("进程异常退出（{code}）：{detail}")
            .with_param("code", returncode)
            .with_param(
                "detail",
                if detail.is_empty() {
                    "N_m3u8DL-RE".to_string()
                } else {
                    detail
                },
            ),
    )
}

pub fn find_output_file(folder: &Path, preferred_suffix: &str) -> Option<PathBuf> {
    if !folder.is_dir() {
        return None;
    }
    let prefix = format!("{OUTPUT_STEM}.");
    let preferred = preferred_suffix.to_lowercase();
    let mut best: Option<(bool, std::time::SystemTime, PathBuf)> = None;
    let entries = std::fs::read_dir(folder).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let suffix = path
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if IGNORED_OUTPUT_SUFFIXES.contains(&suffix.as_str())
            || !name.to_lowercase().starts_with(&prefix)
        {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        let key = (suffix == preferred, mtime);
        let replace = match &best {
            None => true,
            Some((best_preferred, best_time, _)) => {
                key.0 > *best_preferred || (key.0 == *best_preferred && key.1 > *best_time)
            }
        };
        if replace {
            best = Some((key.0, key.1, path));
        }
    }
    best.map(|(_, _, path)| path)
}

pub fn parse_cue_millis(timestamp: &str) -> i64 {
    let normalized = timestamp.replace(',', ".");
    let mut pieces = normalized.splitn(2, '.');
    let hms = pieces.next().unwrap_or("");
    let ms_text = pieces.next().unwrap_or("0");
    let parts: Vec<i64> = hms
        .split(':')
        .filter_map(|part| part.parse::<i64>().ok())
        .collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (0, *minutes, *seconds),
        [hours, minutes, seconds] => (*hours, *minutes, *seconds),
        _ => (0, 0, 0),
    };
    let millis = ms_text.parse::<i64>().unwrap_or(0);
    ((hours * 3600 + minutes * 60 + seconds) * 1000) + millis
}

pub fn format_cue_millis(ms: i64, sep: &str) -> String {
    let clamped = ms.max(0);
    let hours = clamped / 3_600_000;
    let rem = clamped % 3_600_000;
    let minutes = rem / 60_000;
    let rem = rem % 60_000;
    let seconds = rem / 1000;
    let millis = rem % 1000;
    format!("{hours:02}:{minutes:02}:{seconds:02}{sep}{millis:03}")
}

/// 按 `[startSeconds, endSeconds]` 裁切并平移 SRT / WebVTT 时间轴。
pub fn trim_subtitle(content: &str, start_seconds: i64, end_seconds: i64) -> String {
    let normalized = content
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let is_vtt = normalized.trim_start().starts_with("WEBVTT");
    let sep = if is_vtt { "." } else { "," };
    let start_ms = start_seconds.max(0) * 1000;
    let end_ms = if end_seconds > 0 {
        Some(end_seconds * 1000)
    } else {
        None
    };

    let trimmed = normalized.trim();
    let blocks: Vec<&str> = Regex::new(r"\n(?:[ \t]*\n)+")
        .unwrap()
        .split(trimmed)
        .collect();
    let mut header_blocks: Vec<String> = Vec::new();
    let mut cue_blocks: Vec<String> = Vec::new();
    let mut cue_index = 1;

    for (idx, block) in blocks.iter().enumerate() {
        let lines: Vec<&str> = block.split('\n').collect();
        if lines.is_empty() {
            continue;
        }
        if is_vtt && (idx == 0 || VTT_HEADER_RE.is_match(lines[0])) {
            header_blocks.push((*block).to_string());
            continue;
        }
        let mut timed: Option<(usize, regex::Captures<'_>)> = None;
        for (i, line) in lines.iter().enumerate() {
            if let Some(caps) = CUE_TIME_RE.captures(line.trim()) {
                timed = Some((i, caps));
                break;
            }
        }
        let Some((time_line_index, caps)) = timed else {
            continue;
        };
        let cue_start = parse_cue_millis(caps.name("start").unwrap().as_str());
        let cue_end = parse_cue_millis(caps.name("end").unwrap().as_str());
        if cue_end <= start_ms {
            continue;
        }
        if let Some(end) = end_ms {
            if cue_start >= end {
                continue;
            }
        }
        let new_start = cue_start.max(start_ms) - start_ms;
        let new_end = cue_end.min(end_ms.unwrap_or(cue_end)) - start_ms;
        if new_end <= new_start {
            continue;
        }
        let rest = caps.name("rest").map(|m| m.as_str()).unwrap_or("");
        let new_time_line = format!(
            "{} --> {}{}",
            format_cue_millis(new_start, sep),
            format_cue_millis(new_end, sep),
            rest
        );
        let payload = &lines[time_line_index + 1..];
        let mut out_lines: Vec<String> = Vec::new();
        if is_vtt {
            out_lines.extend(lines[..time_line_index].iter().map(|l| l.to_string()));
            out_lines.push(new_time_line);
            out_lines.extend(payload.iter().map(|l| l.to_string()));
        } else {
            out_lines.push(cue_index.to_string());
            out_lines.push(new_time_line);
            out_lines.extend(payload.iter().map(|l| l.to_string()));
            cue_index += 1;
        }
        cue_blocks.push(out_lines.join("\n"));
    }

    if is_vtt {
        if header_blocks.is_empty() {
            header_blocks.push("WEBVTT".to_string());
        }
        let mut all = header_blocks;
        all.extend(cue_blocks);
        format!("{}\n", all.join("\n\n"))
    } else if cue_blocks.is_empty() {
        String::new()
    } else {
        format!("{}\n", cue_blocks.join("\n\n"))
    }
}

pub fn to_legacy_media_track(data: &serde_json::Value) -> MediaTrack {
    if let (Some(selector), Some(label)) = (
        data.get("selector").and_then(|v| v.as_str()),
        data.get("label").and_then(|v| v.as_str()),
    ) {
        return MediaTrack {
            selector: selector.to_string(),
            label: label.to_string(),
            bandwidth: data.get("bandwidth").and_then(|v| v.as_i64()).unwrap_or(0),
        };
    }
    let width = data.get("width").and_then(|v| v.as_i64()).unwrap_or(0);
    let height = data.get("height").and_then(|v| v.as_i64()).unwrap_or(0);
    let codecs = data
        .get("codecs")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let frame_rate = data.get("frameRate").and_then(|v| v.as_f64());
    let mut parts: Vec<String> = Vec::new();
    if width != 0 && height != 0 {
        parts.push(format!("{width}×{height}"));
    }
    if !codecs.is_empty() {
        parts.push(codecs);
    }
    if let Some(rate) = frame_rate {
        if rate != 0.0 {
            let text = if rate.fract() == 0.0 {
                format!("{rate:.0}")
            } else {
                format!("{rate}")
            };
            parts.push(format!("{text}fps"));
        }
    }
    let selector = if width != 0 && height != 0 {
        format!("res=\"^{width}x{height}$\"")
    } else {
        "best".to_string()
    };
    let label = if parts.is_empty() {
        selector.clone()
    } else {
        parts.join(" · ")
    };
    MediaTrack {
        selector,
        label,
        bandwidth: data.get("bandwidth").and_then(|v| v.as_i64()).unwrap_or(0),
    }
}

pub fn match_default_subtitles(configured: &str, steps: &[M3U8SubtitleStep]) -> Vec<String> {
    let wanted: Vec<String> = configured
        .replace(';', ",")
        .split(',')
        .map(|item| item.trim().to_lowercase())
        .filter(|item| !item.is_empty())
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut selected = Vec::new();
    for step in steps {
        let lang = step.language.to_lowercase();
        let key = step.key().to_lowercase();
        let matches = wanted.iter().any(|w| {
            lang == *w
                || lang.starts_with(&format!("{w}-"))
                || lang.starts_with(&format!("{w}_"))
                || key == *w
        });
        if matches {
            selected.push(step.key());
        }
    }
    selected
}

#[derive(Clone, Debug)]
pub struct M3U8TaskStep {
    pub step_index: i32,
    pub status: TaskStatus,
    pub progress: f64,
    pub received_bytes: u64,
    pub speed: u64,
    pub error: Option<TaskError>,
    pub headers: HashMap<String, String>,
    pub subtitle_format: String,
    pub select_video: String,
    pub select_audio: String,
    pub decryption_keys: Vec<String>,
    pub decryption_key_file: String,
    pub mux_imports: Vec<String>,
    pub record_limit: String,
    pub should_append_url_params: bool,
    pub live_status: String,
    pub live_elapsed: String,
    pub task_is_live: bool,
    pub output_folder: PathBuf,
    pub task_name: String,
    pub part_path: PathBuf,
}

impl M3U8TaskStep {
    pub fn new(step_index: i32) -> Self {
        Self {
            step_index,
            status: TaskStatus::Waiting,
            progress: 0.0,
            received_bytes: 0,
            speed: 0,
            error: None,
            headers: HashMap::new(),
            subtitle_format: "SRT".to_string(),
            select_video: "best".to_string(),
            select_audio: "all".to_string(),
            decryption_keys: Vec::new(),
            decryption_key_file: String::new(),
            mux_imports: Vec::new(),
            record_limit: String::new(),
            should_append_url_params: false,
            live_status: String::new(),
            live_elapsed: String::new(),
            task_is_live: false,
            output_folder: PathBuf::new(),
            task_name: String::new(),
            part_path: PathBuf::new(),
        }
    }

    pub fn can_pause(&self) -> bool {
        !self.task_is_live
    }

    pub fn output_path(&self) -> String {
        to_posix_path(&self.output_folder.join(&self.task_name))
    }

    pub fn save_folder(&self) -> PathBuf {
        self.part_path.clone()
    }

    pub fn temp_folder(&self) -> String {
        to_posix_path(&self.save_folder().join("tmp"))
    }

    pub fn set_status(&mut self, status: TaskStatus) {
        self.status = status;
        match status {
            TaskStatus::Completed => {
                self.progress = 100.0;
                self.speed = 0;
                self.error = None;
            }
            TaskStatus::Waiting | TaskStatus::Paused => {
                self.speed = 0;
                self.error = None;
            }
            TaskStatus::Failed => {
                self.speed = 0;
            }
            TaskStatus::Running => {}
        }
    }

    pub fn set_error(&mut self, error: TaskError) {
        self.error = Some(error);
        self.status = TaskStatus::Failed;
        self.speed = 0;
    }

    pub fn reset(&mut self) {
        self.status = TaskStatus::Waiting;
        self.progress = 0.0;
        self.received_bytes = 0;
        self.speed = 0;
        self.error = None;
    }

    pub fn build_transfer_args(
        &self,
        proxy_url: &str,
        config: &M3U8Config,
        ffmpeg_path: &str,
    ) -> Vec<String> {
        let mut args = vec![
            format!("--save-dir={}", to_posix_path(&self.save_folder())),
            format!("--save-name={OUTPUT_STEM}"),
            format!("--tmp-dir={}", self.temp_folder()),
            format!("--thread-count={}", config.thread_count),
            format!("--download-retry-count={}", config.retry_count),
            format!("--http-request-timeout={}", config.request_timeout),
            format!(
                "--concurrent-download={}",
                to_bool(config.should_concurrent_download)
            ),
            format!(
                "--append-url-params={}",
                to_bool(self.should_append_url_params || config.should_append_url_params)
            ),
            format!(
                "--check-segments-count={}",
                to_bool(config.should_check_segments_count)
            ),
            "--del-after-done=true".to_string(),
            format!("--sub-format={}", self.subtitle_format),
            "--write-meta-json=false".to_string(),
            "--no-log=true".to_string(),
            "--no-ansi-color=true".to_string(),
            "--disable-update-check=true".to_string(),
        ];
        if !config.ad_keyword.is_empty() {
            args.push(format!("--ad-keyword={}", config.ad_keyword));
        }
        if config.should_omit_date_info {
            args.push("--no-date-info=true".to_string());
        }
        if config.should_allow_hls_multi_ext_map {
            args.push("--allow-hls-multi-ext-map=true".to_string());
        }
        args.push("--use-system-proxy=false".to_string());
        if !proxy_url.is_empty() {
            args.push(format!("--custom-proxy={proxy_url}"));
        }
        if !ffmpeg_path.is_empty() {
            args.push(format!("--ffmpeg-binary-path={ffmpeg_path}"));
        }
        args.push(format!(
            "--decryption-engine={}",
            decrypt_engine_flag(&config.decryption_engine)
        ));
        args.push(format!(
            "--mp4-real-time-decryption={}",
            to_bool(config.should_use_mp4_real_time_decryption)
        ));
        let decryption_binary = config
            .decryption_binary_path
            .to_string_lossy()
            .trim()
            .to_string();
        if config.decryption_engine != "FFmpeg" && !decryption_binary.is_empty() {
            args.push(format!(
                "--decryption-binary-path={}",
                to_posix_path(Path::new(&decryption_binary))
            ));
        }
        for key in &self.decryption_keys {
            let text = key.trim();
            if is_valid_decryption_key(text) {
                args.push(format!("--key={text}"));
            }
        }
        let key_file = self.decryption_key_file.trim();
        if !key_file.is_empty() {
            args.push(format!(
                "--key-text-file={}",
                to_posix_path(Path::new(key_file))
            ));
        }
        args
    }

    pub fn build_command(
        &self,
        source: &str,
        proxy_url: &str,
        config: &M3U8Config,
        ffmpeg_path: &str,
        start_time: i64,
        end_time: i64,
        duration: i64,
    ) -> Vec<String> {
        let mut args = vec![source.to_string()];
        args.extend(self.build_transfer_args(proxy_url, config, ffmpeg_path));
        if self.select_video == "none" {
            args.push("--drop-video=for=all".to_string());
        } else {
            let selector = if self.select_video.is_empty() {
                "best"
            } else {
                &self.select_video
            };
            args.push(format!("--select-video={selector}"));
        }
        if self.select_audio == "none" {
            args.push("--drop-audio=for=all".to_string());
        } else {
            let selector = if self.select_audio.is_empty() {
                "all"
            } else {
                &self.select_audio
            };
            args.push(format!("--select-audio={selector}"));
        }
        args.push("--drop-subtitle=for=all".to_string());

        let is_trimmed = start_time > 0 || end_time > 0;
        if is_trimmed && !self.task_is_live {
            let end_sec = if end_time != 0 { end_time } else { duration };
            let range_end = if end_sec > 0 {
                to_hms(end_sec)
            } else {
                String::new()
            };
            args.push(format!("--custom-range={}-{range_end}", to_hms(start_time)));
        }

        if self.task_is_live {
            args.push("--live-real-time-merge=true".to_string());
            args.push("--live-keep-segments=false".to_string());
            args.push("--live-pipe-mux=true".to_string());
            if config.live_wait_time > 0 {
                args.push(format!("--live-wait-time={}", config.live_wait_time));
            }
            if config.live_take_count > 0 {
                args.push(format!("--live-take-count={}", config.live_take_count));
            }
            if !self.record_limit.is_empty() {
                args.push(format!("--live-record-limit={}", self.record_limit));
            }
        } else {
            let suffix = Path::new(&self.task_name)
                .extension()
                .map(|ext| ext.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let mux_format = MUX_FORMATS
                .iter()
                .find(|(key, _)| *key == suffix)
                .map(|(_, value)| *value)
                .unwrap_or("mp4");
            args.push(format!("--mux-after-done=format={mux_format}:muxer=ffmpeg"));
        }
        for import in &self.mux_imports {
            let text = import.trim();
            if !text.is_empty() {
                args.push(format!("--mux-import={text}"));
            }
        }
        args
    }

    pub fn build_process_env(&self, config: &M3U8Config) -> Option<HashMap<String, String>> {
        let decryption_binary = config
            .decryption_binary_path
            .to_string_lossy()
            .trim()
            .to_string();
        if config.decryption_engine != "FFmpeg" && !decryption_binary.is_empty() {
            let binary_dir = Path::new(&decryption_binary)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let current_path = std::env::var("PATH").unwrap_or_default();
            let separator = if cfg!(windows) { ";" } else { ":" };
            let path_value = if current_path.is_empty() {
                binary_dir
            } else {
                format!("{binary_dir}{separator}{current_path}")
            };
            let mut env: HashMap<String, String> = std::env::vars().collect();
            env.insert("PATH".to_string(), path_value);
            return Some(env);
        }
        None
    }

    pub fn parse_output_line(&mut self, line: &str, task_file_size: &mut u64, is_main_step: bool) {
        let text = line.trim();
        if text.is_empty() {
            return;
        }
        if let Some(caps) = last_capture(&VOD_PROGRESS_RE, text) {
            self.progress = caps
                .get(3)
                .and_then(|m| m.as_str().parse::<f64>().ok())
                .unwrap_or(0.0);
            if let Some(bytes_val) = caps.get(4) {
                let unit = caps.get(5).map(|m| m.as_str()).unwrap_or("B");
                let value = bytes_val.as_str().parse::<f64>().unwrap_or(0.0);
                self.received_bytes = to_bytes(value, unit);
                if is_main_step {
                    if let (Some(total_val), Some(total_unit)) = (caps.get(6), caps.get(7)) {
                        let total_size = to_bytes(
                            total_val.as_str().parse::<f64>().unwrap_or(0.0),
                            total_unit.as_str(),
                        );
                        if total_size > 0 {
                            *task_file_size = total_size;
                        }
                    }
                }
            }
            let speed_val = caps
                .get(8)
                .and_then(|m| m.as_str().parse::<f64>().ok())
                .unwrap_or(0.0);
            let speed_unit = caps.get(9).map(|m| m.as_str()).unwrap_or("Bps");
            self.speed = to_bytes(speed_val, speed_unit);
            return;
        }
        if let Some(caps) = last_capture(&LIVE_PROGRESS_RE, text) {
            self.live_elapsed = caps
                .get(1)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            self.live_status = caps
                .get(3)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            self.progress = caps
                .get(4)
                .and_then(|m| m.as_str().parse::<f64>().ok())
                .unwrap_or(0.0);
            if caps.get(5).map(|m| m.as_str()) == Some("-") {
                self.speed = 0;
            } else if let (Some(value), Some(unit)) = (caps.get(6), caps.get(7)) {
                let parsed = value.as_str().parse::<f64>().unwrap_or(0.0);
                self.speed = to_bytes(parsed, unit.as_str());
            }
            return;
        }
        if let Some(caps) = last_capture(&LIVE_RECORD_RE, text) {
            self.live_elapsed = caps
                .get(1)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            self.live_status = caps
                .get(3)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            if caps.get(4).map(|m| m.as_str()) == Some("-") {
                self.speed = 0;
            } else if let (Some(value), Some(unit)) = (caps.get(5), caps.get(6)) {
                let parsed = value.as_str().parse::<f64>().unwrap_or(0.0);
                self.speed = to_bytes(parsed, unit.as_str());
            }
        }
    }

    pub fn move_output(&mut self, task_file_size: &mut u64) -> bool {
        let target = PathBuf::from(self.output_path());
        if let Ok(meta) = std::fs::metadata(&target) {
            if meta.is_file() && meta.len() > 0 {
                *task_file_size = (*task_file_size).max(meta.len());
                return true;
            }
        }
        let suffix = target
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        let Some(found) = find_output_file(&self.save_folder(), &suffix) else {
            return false;
        };
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        for attempt in 0..5 {
            match std::fs::rename(&found, &target) {
                Ok(()) => break,
                Err(error) => {
                    if attempt == 4 {
                        if target.exists() {
                            let _ = std::fs::remove_file(&target);
                            if std::fs::rename(&found, &target).is_ok() {
                                break;
                            }
                        }
                        let _ = error;
                    }
                    thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        if let Ok(meta) = std::fs::metadata(&target) {
            *task_file_size = (*task_file_size).max(meta.len());
        }
        true
    }
}

#[derive(Clone, Debug)]
pub struct M3U8SubtitleStep {
    pub base: M3U8TaskStep,
    pub language: String,
    pub name: String,
    pub selector: String,
    pub output_folder: PathBuf,
    pub subtitle_languages: Vec<String>,
}

impl M3U8SubtitleStep {
    pub fn new(step_index: i32) -> Self {
        Self {
            base: M3U8TaskStep::new(step_index),
            language: String::new(),
            name: String::new(),
            selector: String::new(),
            output_folder: PathBuf::new(),
            subtitle_languages: Vec::new(),
        }
    }

    pub fn key(&self) -> String {
        if !self.language.is_empty() {
            self.language.clone()
        } else {
            self.name.clone()
        }
    }

    pub fn output_path(&self) -> String {
        let key = self.key();
        if !self.subtitle_languages.contains(&key) {
            return String::new();
        }
        let stem = to_safe_filename(&key, "subtitle", 200);
        let suffix = format!("{}.{}", stem, self.base.subtitle_format.to_lowercase());
        let out_stem = Path::new(&self.base.task_name)
            .file_stem()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.base.task_name.clone());
        format!(
            "{}",
            to_posix_path(&self.output_folder.join(format!("{out_stem}.{suffix}")))
        )
    }

    pub fn save_folder(&self) -> PathBuf {
        self.base
            .part_path
            .join(format!("subtitle{}", self.base.step_index))
    }

    pub fn build_command(
        &self,
        source: &str,
        proxy_url: &str,
        config: &M3U8Config,
        ffmpeg_path: &str,
    ) -> Vec<String> {
        let selector = if !self.selector.is_empty() {
            self.selector.clone()
        } else if !self.language.is_empty() {
            eq_selector("lang", &self.language)
        } else {
            eq_selector("name", &self.name)
        };
        let mut args = vec![source.to_string()];
        args.extend(
            self.base
                .build_transfer_args(proxy_url, config, ffmpeg_path),
        );
        args.push(format!("--select-subtitle={selector}:for=best"));
        args
    }

    pub fn move_output(
        &mut self,
        task_name: &str,
        output_folder: &Path,
        is_trimmed: bool,
        start_time: i64,
        end_time: i64,
    ) -> bool {
        let key = self.key();
        let target = if self.subtitle_languages.contains(&key) {
            let stem = to_safe_filename(&key, "subtitle", 200);
            let out_stem = Path::new(task_name)
                .file_stem()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| task_name.to_string());
            output_folder.join(format!(
                "{out_stem}.{stem}.{}",
                self.base.subtitle_format.to_lowercase()
            ))
        } else {
            PathBuf::new()
        };
        if target.as_os_str().is_empty() {
            delete_placeholder(&target);
            return true;
        }
        let suffix = target
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        let Some(found) = find_output_file(&self.save_folder(), &suffix) else {
            delete_placeholder(&target);
            return true;
        };
        let found_suffix = found
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if found_suffix != suffix {
            delete_placeholder(&target);
            return true;
        }
        if is_trimmed {
            let text = std::fs::read_to_string(&found).unwrap_or_default();
            let trimmed = trim_subtitle(&text, start_time, end_time);
            let _ = std::fs::write(&found, trimmed);
        }
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::rename(&found, &target).is_err() {
            let _ = std::fs::remove_file(&target);
            let _ = std::fs::rename(&found, &target);
        }
        true
    }
}

/// 对应上游 `M3U8SubtitleStep.run`（继承自 `M3U8TaskStep.run`）的字幕步骤执行。
pub fn run_subtitle_step(
    task: &mut M3U8Task,
    subtitle_index: usize,
    runtime: &super::m3u8_config::M3U8Runtime,
    config: &M3U8Config,
    ffmpeg_path: &str,
    cancel: Arc<AtomicBool>,
) -> Result<(), TaskError> {
    run_subtitle_step_with_hooks(
        task,
        subtitle_index,
        runtime,
        config,
        ffmpeg_path,
        cancel,
        None,
    )
}

/// 带 Ghost 执行钩子的字幕 Side File 下载：代理流同样上报全局 SpeedMeter 并受全局限速约束。
pub fn run_subtitle_step_with_hooks(
    task: &mut M3U8Task,
    subtitle_index: usize,
    runtime: &super::m3u8_config::M3U8Runtime,
    config: &M3U8Config,
    ffmpeg_path: &str,
    cancel: Arc<AtomicBool>,
    hooks: Option<&super::runner::RunHooks>,
) -> Result<(), TaskError> {
    let Some(mut step) = task.subtitle_steps.get(subtitle_index).cloned() else {
        return Ok(());
    };
    if !task.subtitle_languages.contains(&step.key()) {
        return Ok(());
    }
    step.base.set_status(TaskStatus::Running);
    task.subtitle_steps[subtitle_index] = step.clone();
    let exec_path = runtime.path();
    if exec_path.is_empty() {
        let error = TaskError::new("{name} 未安装，请在设置中安装")
            .with_param("name", super::m3u8_config::M3U8_BINARY_NAME);
        step.base.set_error(error.clone());
        task.subtitle_steps[subtitle_index] = step;
        task.update_status();
        return Err(error);
    }
    let _ = std::fs::create_dir_all(step.save_folder());
    let env = step.base.build_process_env(config);
    let (report_speed, wait_speed_limit): (
        super::m3u8_proxy::SpeedCallback,
        super::m3u8_proxy::WaitCallback,
    ) = match hooks {
        Some(hooks) => {
            let report = hooks.report_speed.clone();
            (
                Arc::new(move |bytes: usize| report(bytes as u64)),
                hooks.wait_speed_limit.clone(),
            )
        }
        None => (Arc::new(|_| {}), Arc::new(|| {})),
    };
    let proxy_handle = match super::m3u8_proxy::ProxyHandle::start(
        Some(&step.base.headers),
        Some(config.request_timeout.max(1) as u64),
        report_speed,
        wait_speed_limit,
    ) {
        Ok(handle) => handle,
        Err(error) => {
            let error = TaskError::new("代理启动失败：{detail}").with_param("detail", error);
            step.base.set_error(error.clone());
            task.subtitle_steps[subtitle_index] = step;
            task.update_status();
            return Err(error);
        }
    };
    let source = if super::m3u8_vimeo::match_vimeo_playlist(&task.url) {
        match write_vimeo_source(task, config) {
            Ok(path) => path,
            Err(error) => {
                step.base.set_error(error.clone());
                task.subtitle_steps[subtitle_index] = step;
                task.update_status();
                return Err(error);
            }
        }
    } else {
        task.url.clone()
    };
    let command = step.build_command(&source, &proxy_handle.url, config, ffmpeg_path);
    let exec_file = PathBuf::from(&exec_path);
    let mut cmd = Command::new(&exec_file);
    cmd.args(&command)
        .current_dir(exec_file.parent().unwrap_or_else(|| Path::new(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env_map) = env {
        cmd.env_clear();
        cmd.envs(env_map);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            let error = TaskError::new("启动进程失败：{detail}").with_param("detail", error);
            step.base.set_error(error.clone());
            task.subtitle_steps[subtitle_index] = step;
            task.update_status();
            return Err(error);
        }
    };

    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;
    let (sender, receiver) = mpsc::channel::<String>();
    let mut readers = Vec::new();
    let mut streams: Vec<Box<dyn std::io::Read + Send>> = Vec::new();
    if let Some(out) = child.stdout.take() {
        streams.push(Box::new(out));
    }
    if let Some(err) = child.stderr.take() {
        streams.push(Box::new(err));
    }
    for stream in streams {
        let sender = sender.clone();
        readers.push(thread::spawn(move || {
            let reader = BufReader::new(stream);
            for line in reader.lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        }));
    }
    drop(sender);

    let mut output = String::new();
    let mut exit_code: Option<i32> = None;
    let mut channel_closed = false;
    let mut cancelled = false;
    let mut task_file_size = task.file_size;
    loop {
        if cancel.load(Ordering::SeqCst) && !cancelled {
            cancelled = true;
            let _ = child.kill();
        }
        if exit_code.is_none() {
            if let Ok(Some(status)) = child.try_wait() {
                exit_code = Some(status.code().unwrap_or(-1));
            }
        }
        if !channel_closed {
            match receiver.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(line) => {
                    step.base
                        .parse_output_line(&line, &mut task_file_size, false);
                    output.push_str(&line);
                    output.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => channel_closed = true,
            }
        } else if exit_code.is_none() {
            thread::sleep(std::time::Duration::from_millis(20));
        }
        if exit_code.is_some() && channel_closed {
            break;
        }
    }
    for reader in readers {
        let _ = reader.join();
    }
    drop(proxy_handle);

    if cancelled {
        step.base.set_status(TaskStatus::Paused);
        task.subtitle_steps[subtitle_index] = step;
        task.update_status();
        return Ok(());
    }
    let returncode = exit_code.unwrap_or(-1);
    if let Some(error) = parse_error(&output, returncode, task.has_decryption_key()) {
        step.base.set_error(error.clone());
        task.subtitle_steps[subtitle_index] = step;
        task.update_status();
        return Err(error);
    }
    let trimmed = task.is_trimmed();
    step.move_output(
        &task.name,
        &task.output_folder,
        trimmed,
        task.start_time,
        task.end_time,
    );
    step.base.set_status(TaskStatus::Completed);
    task.subtitle_steps[subtitle_index] = step;
    task.update_status();
    Ok(())
}

#[derive(Clone, Debug)]
pub struct M3U8Task {
    pub name: String,
    pub url: String,
    pub task_id: String,
    pub status: TaskStatus,
    pub is_live: bool,
    pub duration: i64,
    pub start_time: i64,
    pub end_time: i64,
    pub base_name: String,
    pub streams: Vec<MediaTrack>,
    pub audio_tracks: Vec<MediaTrack>,
    pub drm: DrmInfo,
    pub subtitle_languages: Vec<String>,
    pub file_size: u64,
    pub output_folder: PathBuf,
    pub main_step: M3U8TaskStep,
    pub subtitle_steps: Vec<M3U8SubtitleStep>,
    pub completed_at: i64,
}

impl M3U8Task {
    pub fn new(
        name: impl Into<String>,
        url: impl Into<String>,
        output_folder: PathBuf,
        is_live: bool,
        duration: i64,
        streams: Vec<MediaTrack>,
        audio_tracks: Vec<MediaTrack>,
        drm: DrmInfo,
    ) -> Self {
        let name = name.into();
        let safe_name = to_safe_filename(&name, "stream", 200);
        let mut task = Self {
            name: safe_name.clone(),
            url: url.into(),
            task_id: format!("tsk_{}", uuid::Uuid::new_v4().simple()),
            status: TaskStatus::Waiting,
            is_live,
            duration: if is_live { 0 } else { duration },
            start_time: 0,
            end_time: 0,
            base_name: String::new(),
            streams,
            audio_tracks,
            drm,
            subtitle_languages: Vec::new(),
            file_size: 1,
            output_folder,
            main_step: M3U8TaskStep::new(1),
            subtitle_steps: Vec::new(),
            completed_at: 0,
        };
        let (stem, ext) = split_stem_ext(&safe_name);
        let clean_stem = TIME_SUFFIX_RE.replace(&stem, "$1").to_string();
        task.base_name = to_safe_filename(&format!("{clean_stem}{ext}"), &safe_name, 200);
        task.sync_steps();
        task.update_status();
        task
    }

    pub fn part_path(&self) -> PathBuf {
        PathBuf::from(format!(
            "{}.ghd",
            self.output_folder.join(&self.name).display()
        ))
    }

    pub fn output_path(&self) -> PathBuf {
        self.output_folder.join(&self.name)
    }

    pub fn file_size_value(&self) -> u64 {
        self.file_size
    }

    pub fn is_trimmed(&self) -> bool {
        self.start_time > 0 || self.end_time > 0
    }

    pub fn has_decryption_key(&self) -> bool {
        self.main_step
            .decryption_keys
            .iter()
            .any(|key| is_valid_decryption_key(key))
            || !self.main_step.decryption_key_file.trim().is_empty()
    }

    pub fn sync_steps(&mut self) {
        let part = self.part_path();
        self.main_step.task_is_live = self.is_live;
        self.main_step.output_folder = self.output_folder.clone();
        self.main_step.task_name = self.name.clone();
        self.main_step.part_path = part.clone();
        self.main_step.step_index = 1;
        for (index, step) in self.subtitle_steps.iter_mut().enumerate() {
            step.base.step_index = (index + 2) as i32;
            step.base.task_is_live = self.is_live;
            step.base.output_folder = self.output_folder.clone();
            step.base.task_name = self.name.clone();
            step.base.part_path = part.clone();
            step.output_folder = self.output_folder.clone();
            step.subtitle_languages = self.subtitle_languages.clone();
        }
    }

    pub fn update_status(&mut self) {
        let mut statuses: Vec<TaskStatus> = vec![self.main_step.status];
        for sub in &self.subtitle_steps {
            if self.subtitle_languages.contains(&sub.key()) {
                statuses.push(sub.base.status);
            }
        }
        if statuses.contains(&TaskStatus::Failed) {
            self.status = TaskStatus::Failed;
        } else if statuses.contains(&TaskStatus::Running) {
            self.status = TaskStatus::Running;
        } else if statuses.iter().all(|s| *s == TaskStatus::Completed) {
            self.status = TaskStatus::Completed;
        } else if statuses.contains(&TaskStatus::Paused) {
            self.status = TaskStatus::Paused;
        } else {
            self.status = TaskStatus::Waiting;
        }
    }

    pub fn subtitle_choices(&self) -> Vec<(String, String)> {
        self.subtitle_steps
            .iter()
            .map(|step| {
                let key = step.key();
                let label = if step.name.is_empty() {
                    key.clone()
                } else {
                    step.name.clone()
                };
                (key, label)
            })
            .collect()
    }

    pub fn apply_trim_name(&mut self) {
        if !self.is_trimmed() {
            self.name = self.base_name.clone();
            return;
        }
        let (stem, ext) = split_stem_ext(&self.base_name);
        let time_suffix = build_time_suffix(self.start_time as f64, self.end_time as f64);
        self.name = to_safe_filename(&format!("{stem} {time_suffix}{ext}"), &self.base_name, 200);
        self.sync_steps();
    }

    pub fn set_name(&mut self, name: &str) {
        let mut next = name.to_string();
        let suffix = Path::new(name)
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if MANIFEST_SUFFIXES.contains(&suffix.as_str()) {
            let current_suffix = Path::new(&self.name)
                .extension()
                .map(|ext| format!(".{}", ext.to_string_lossy()))
                .unwrap_or_else(|| {
                    if self.is_live {
                        ".ts".to_string()
                    } else {
                        ".mp4".to_string()
                    }
                });
            let stem_len = name.len() - suffix.len();
            next = format!("{}{}", &name[..stem_len], current_suffix);
        }
        self.name = to_safe_filename(&next, &self.name.clone(), 200);
        let (stem, ext) = split_stem_ext(&self.name);
        let clean_stem = TIME_SUFFIX_RE.replace(&stem, "$1").to_string();
        self.base_name = to_safe_filename(&format!("{clean_stem}{ext}"), &self.name, 200);
        if self.is_trimmed() {
            self.apply_trim_name();
        }
        self.sync_steps();
    }

    pub fn set_time_range(&mut self, start_time: i64, end_time: i64) {
        let start = start_time.max(0);
        let mut end = end_time.max(0);
        if self.duration > 0 {
            end = if end > 0 {
                end.min(self.duration)
            } else {
                self.duration
            };
        }
        let normalize = (start == 0 && (end == 0 || (self.duration > 0 && end >= self.duration)))
            || (end > 0 && end <= start);
        if normalize {
            self.start_time = 0;
            self.end_time = 0;
        } else {
            self.start_time = start;
            self.end_time = end;
        }
        self.apply_trim_name();
        self.sync_steps();
    }

    /// 对应上游 `M3U8Task.setOptions`；输入是已解析的键值选项。
    pub fn set_options(&mut self, options: &HashMap<String, serde_json::Value>) {
        let mut sanitized = options.clone();
        let prev_video = self.main_step.select_video.clone();
        let prev_audio = self.main_step.select_audio.clone();
        let previous_part = self.part_path();
        if sanitized.contains_key("selectVideo") || sanitized.contains_key("selectAudio") {
            let mut next_video = sanitized
                .get("selectVideo")
                .and_then(|v| v.as_str())
                .unwrap_or(&self.main_step.select_video)
                .to_string();
            if next_video.is_empty() {
                next_video = "best".to_string();
            }
            let mut next_audio = sanitized
                .get("selectAudio")
                .and_then(|v| v.as_str())
                .unwrap_or(&self.main_step.select_audio)
                .to_string();
            if next_audio.is_empty() {
                next_audio = "all".to_string();
            }
            if self.audio_tracks.is_empty() && next_video == "none" {
                next_video = if !self.main_step.select_video.is_empty()
                    && self.main_step.select_video != "none"
                {
                    self.main_step.select_video.clone()
                } else {
                    "best".to_string()
                };
            }
            if next_video == "none" && next_audio == "none" {
                if !self.main_step.select_video.is_empty() && self.main_step.select_video != "none"
                {
                    next_video = self.main_step.select_video.clone();
                } else if !self.main_step.select_audio.is_empty()
                    && self.main_step.select_audio != "none"
                {
                    next_audio = self.main_step.select_audio.clone();
                } else {
                    next_video = "best".to_string();
                }
            }
            if sanitized.contains_key("selectVideo") || next_video != self.main_step.select_video {
                sanitized.insert(
                    "selectVideo".to_string(),
                    serde_json::Value::String(next_video),
                );
            }
            if sanitized.contains_key("selectAudio") || next_audio != self.main_step.select_audio {
                sanitized.insert(
                    "selectAudio".to_string(),
                    serde_json::Value::String(next_audio),
                );
            }
        }

        if let Some(value) = sanitized.get("headers").and_then(|v| v.as_object()) {
            self.main_step.headers = value
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect();
        }
        if let Some(value) = sanitized.get("recordLimit").and_then(|v| v.as_str()) {
            self.main_step.record_limit = value.to_string();
        }
        if let Some(value) = sanitized.get("decryptionKeys").and_then(|v| v.as_array()) {
            self.main_step.decryption_keys = value
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
        }
        if let Some(value) = sanitized.get("decryptionKeyFile").and_then(|v| v.as_str()) {
            self.main_step.decryption_key_file = value.to_string();
        }
        if let Some(value) = sanitized.get("muxImports").and_then(|v| v.as_array()) {
            self.main_step.mux_imports = value
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
        }
        if let Some(value) = sanitized.get("selectVideo").and_then(|v| v.as_str()) {
            self.main_step.select_video = if value.is_empty() {
                "best".to_string()
            } else {
                value.to_string()
            };
        }
        if let Some(value) = sanitized.get("selectAudio").and_then(|v| v.as_str()) {
            self.main_step.select_audio = if value.is_empty() {
                "all".to_string()
            } else {
                value.to_string()
            };
        }
        if let Some(value) = sanitized
            .get("subtitleLanguages")
            .and_then(|v| v.as_array())
        {
            self.subtitle_languages = value
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
        }
        if self.main_step.select_video != prev_video || self.main_step.select_audio != prev_audio {
            let should_reset = matches!(
                self.main_step.status,
                TaskStatus::Paused | TaskStatus::Failed
            ) || self.main_step.progress > 0.0
                || self.main_step.received_bytes > 0;
            if should_reset {
                self.main_step.reset();
                let _ = std::fs::remove_dir_all(previous_part.join("tmp"));
                if self.part_path() != previous_part {
                    let _ = std::fs::remove_dir_all(self.part_path().join("tmp"));
                }
            }
        }
        self.sync_steps();
        self.update_status();
    }

    pub fn to_draft_summary(&self, live_label: &str) -> String {
        if self.is_live {
            return live_label.to_string();
        }
        if self.duration <= 0 {
            return "--".to_string();
        }
        let seconds = if self.is_trimmed() {
            let effective_end = if self.end_time != 0 {
                self.end_time
            } else {
                self.duration
            };
            if effective_end > self.start_time {
                effective_end - self.start_time
            } else {
                self.duration
            }
        } else {
            self.duration
        };
        let seconds = seconds.max(1);
        let hours = seconds / 3600;
        let rem = seconds % 60;
        let _ = rem;
        let rem_after_h = seconds % 3600;
        let minutes = rem_after_h / 60;
        let secs = rem_after_h % 60;
        let duration_text = if hours > 0 {
            format!("{hours}:{minutes:02}:{secs:02}")
        } else {
            format!("{minutes:02}:{secs:02}")
        };
        let select_video = &self.main_step.select_video;
        let select_audio = &self.main_step.select_audio;
        let mut bandwidth = 0_i64;
        if select_video != "none" && !self.streams.is_empty() {
            let matched = if select_video.is_empty() || select_video == "best" {
                None
            } else {
                self.streams
                    .iter()
                    .find(|track| track.selector == *select_video)
            };
            bandwidth += matched.unwrap_or(&self.streams[0]).bandwidth;
        }
        if select_audio != "none" && !self.audio_tracks.is_empty() {
            if select_audio == "all" {
                bandwidth += self.audio_tracks.iter().map(|t| t.bandwidth).sum::<i64>();
            } else if select_audio.is_empty() || select_audio == "best" {
                bandwidth += self.audio_tracks[0].bandwidth;
            } else if let Some(matched) = self
                .audio_tracks
                .iter()
                .find(|track| track.selector == *select_audio)
            {
                bandwidth += matched.bandwidth;
            }
        }
        if bandwidth > 0 {
            let approx_bytes = (seconds as f64 * bandwidth as f64 / 8.0) as i64;
            if approx_bytes > 0 {
                return format!("{duration_text} · ~{}", to_readable_size(approx_bytes));
            }
        }
        duration_text
    }
}

/// 阻塞子进程执行辅助：流式读取 stdout+stderr（合并），按行回调，支持取消时终止进程。
pub struct M3U8ProcessRunner {
    pub child: Arc<std::sync::Mutex<Option<Child>>>,
    pub stopping: Arc<AtomicBool>,
}

impl M3U8ProcessRunner {
    pub fn spawn(
        exec_path: &Path,
        command: &[String],
        env: Option<&HashMap<String, String>>,
        on_line: impl FnMut(&str) + Send + 'static,
    ) -> std::io::Result<(Self, thread::JoinHandle<String>)> {
        let mut cmd = Command::new(exec_path);
        cmd.args(command)
            .current_dir(exec_path.parent().unwrap_or_else(|| Path::new(".")))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(env_map) = env {
            cmd.env_clear();
            cmd.envs(env_map);
        }
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let child_handle = Arc::new(std::sync::Mutex::new(Some(child)));
        let stopping = Arc::new(AtomicBool::new(false));
        let callback = Arc::new(std::sync::Mutex::new(on_line));
        let output = Arc::new(std::sync::Mutex::new(String::new()));
        let mut readers: Vec<thread::JoinHandle<()>> = Vec::new();
        for stream in [
            stdout.map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
            stderr.map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let callback = callback.clone();
            let output = output.clone();
            readers.push(thread::spawn(move || {
                use std::io::{BufRead, BufReader};
                let reader = BufReader::new(stream);
                for line in reader.lines().map_while(Result::ok) {
                    if let Ok(mut buffer) = output.lock() {
                        buffer.push_str(&line);
                        buffer.push('\n');
                    }
                    if let Ok(mut cb) = callback.lock() {
                        (*cb)(&line);
                    }
                }
            }));
        }
        let handle = thread::spawn(move || {
            for reader in readers {
                let _ = reader.join();
            }
            output.lock().map(|s| s.clone()).unwrap_or_default()
        });
        Ok((
            Self {
                child: child_handle,
                stopping,
            },
            handle,
        ))
    }

    pub fn terminate(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.kill();
            }
        }
    }

    pub fn wait(&self) -> Option<i32> {
        loop {
            let mut guard = self.child.lock().ok()?;
            let child = guard.as_mut()?;
            match child.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) => {
                    drop(guard);
                    thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(_) => return None,
            }
        }
    }
}

/// 对应上游 `M3U8TaskStep.run` 的主步骤执行入口（阻塞版）。
///
/// 返回 `Ok(())` 时步骤状态已更新为 Completed/Paused（取消时按上游置 Paused，
/// 直播取消先尝试移动输出后置 Completed）；失败时步骤带入 `TaskError`。
pub fn run_main_step(
    task: &mut M3U8Task,
    runtime: &super::m3u8_config::M3U8Runtime,
    config: &M3U8Config,
    ffmpeg_path: &str,
    cancel: Arc<AtomicBool>,
) -> Result<(), TaskError> {
    run_main_step_with_progress(task, runtime, config, ffmpeg_path, cancel, None)
}

/// 带逐行进度钩子的主步骤执行；`on_step(step, file_size)` 在每行输出解析后回调。
pub fn run_main_step_with_progress(
    task: &mut M3U8Task,
    runtime: &super::m3u8_config::M3U8Runtime,
    config: &M3U8Config,
    ffmpeg_path: &str,
    cancel: Arc<AtomicBool>,
    on_step: Option<&mut dyn FnMut(&M3U8TaskStep, u64)>,
) -> Result<(), TaskError> {
    run_main_step_with_hooks(task, runtime, config, ffmpeg_path, cancel, on_step, None)
}

/// 带进度回调与 Ghost 执行钩子的主步骤：代理读取的字节上报 SpeedMeter，
/// 并按 GeneralConfig 限速等待（对应上游 `M3U8TaskStep.run(reportSpeed, waitForSpeedLimit)`）。
pub fn run_main_step_with_hooks(
    task: &mut M3U8Task,
    runtime: &super::m3u8_config::M3U8Runtime,
    config: &M3U8Config,
    ffmpeg_path: &str,
    cancel: Arc<AtomicBool>,
    mut on_step: Option<&mut dyn FnMut(&M3U8TaskStep, u64)>,
    hooks: Option<&super::runner::RunHooks>,
) -> Result<(), TaskError> {
    let mut step = task.main_step.clone();
    step.set_status(TaskStatus::Running);
    step.task_is_live = task.is_live;
    step.output_folder = task.output_folder.clone();
    step.task_name = task.name.clone();
    step.part_path = task.part_path();

    let exec_path = runtime.path();
    if exec_path.is_empty() {
        let error = TaskError::new("{name} 未安装，请在设置中安装")
            .with_param("name", crate::engines::ghost::m3u8_config::M3U8_BINARY_NAME);
        step.set_error(error.clone());
        task.main_step = step;
        task.update_status();
        return Err(error);
    }
    let _ = std::fs::create_dir_all(step.temp_folder());
    let env = step.build_process_env(config);

    let (report_speed, wait_speed_limit): (
        super::m3u8_proxy::SpeedCallback,
        super::m3u8_proxy::WaitCallback,
    ) = match hooks {
        Some(hooks) => {
            let report = hooks.report_speed.clone();
            (
                Arc::new(move |bytes: usize| report(bytes as u64)),
                hooks.wait_speed_limit.clone(),
            )
        }
        None => (Arc::new(|_| {}), Arc::new(|| {})),
    };
    let proxy_handle = match super::m3u8_proxy::ProxyHandle::start(
        Some(&step.headers),
        Some(config.request_timeout.max(1) as u64),
        report_speed,
        wait_speed_limit,
    ) {
        Ok(handle) => handle,
        Err(error) => {
            let error = TaskError::new("代理启动失败：{detail}").with_param("detail", error);
            step.set_error(error.clone());
            task.main_step = step;
            task.update_status();
            return Err(error);
        }
    };

    let source = if super::m3u8_vimeo::match_vimeo_playlist(&task.url) {
        match write_vimeo_source(task, config) {
            Ok(path) => path,
            Err(error) => {
                step.set_error(error.clone());
                task.main_step = step;
                task.update_status();
                return Err(error);
            }
        }
    } else {
        task.url.clone()
    };
    let command = step.build_command(
        &source,
        &proxy_handle.url,
        config,
        ffmpeg_path,
        task.start_time,
        task.end_time,
        task.duration,
    );
    let exec_file = PathBuf::from(&exec_path);
    let mut cmd = Command::new(&exec_file);
    cmd.args(&command)
        .current_dir(exec_file.parent().unwrap_or_else(|| Path::new(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env_map) = env {
        cmd.env_clear();
        cmd.envs(env_map);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            let error = TaskError::new("启动进程失败：{detail}").with_param("detail", error);
            step.set_error(error.clone());
            task.main_step = step;
            task.update_status();
            return Err(error);
        }
    };

    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;
    let (sender, receiver) = mpsc::channel::<String>();
    let mut readers = Vec::new();
    let mut streams: Vec<Box<dyn std::io::Read + Send>> = Vec::new();
    if let Some(out) = child.stdout.take() {
        streams.push(Box::new(out));
    }
    if let Some(err) = child.stderr.take() {
        streams.push(Box::new(err));
    }
    for stream in streams {
        let sender = sender.clone();
        readers.push(thread::spawn(move || {
            let reader = BufReader::new(stream);
            for line in reader.lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        }));
    }
    drop(sender);

    let mut output = String::new();
    let mut exit_code: Option<i32> = None;
    let mut channel_closed = false;
    let mut cancelled = false;
    let mut task_file_size = task.file_size;
    loop {
        if cancel.load(Ordering::SeqCst) && !cancelled {
            cancelled = true;
            let _ = child.kill();
        }
        if exit_code.is_none() {
            if let Ok(Some(status)) = child.try_wait() {
                exit_code = Some(status.code().unwrap_or(-1));
            }
        }
        if !channel_closed {
            match receiver.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(line) => {
                    step.parse_output_line(&line, &mut task_file_size, true);
                    if let Some(hook) = on_step.as_deref_mut() {
                        hook(&step, task_file_size);
                    }
                    output.push_str(&line);
                    output.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => channel_closed = true,
            }
        } else if exit_code.is_none() {
            thread::sleep(std::time::Duration::from_millis(20));
        }
        if exit_code.is_some() && channel_closed {
            break;
        }
    }
    for reader in readers {
        let _ = reader.join();
    }
    drop(proxy_handle);
    task.file_size = task_file_size;

    if cancelled {
        if task.is_live {
            let _ = step.move_output(&mut task.file_size);
            step.set_status(TaskStatus::Completed);
        } else {
            step.set_status(TaskStatus::Paused);
        }
        task.main_step = step;
        task.sync_steps();
        task.update_status();
        return Ok(());
    }

    let returncode = exit_code.unwrap_or(-1);
    if let Some(error) = parse_error(&output, returncode, task.has_decryption_key()) {
        step.set_error(error.clone());
        task.main_step = step;
        task.sync_steps();
        task.update_status();
        return Err(error);
    }
    if !step.move_output(&mut task.file_size) {
        let detail = {
            let diag = parse_diagnostic(&output);
            if diag.is_empty() {
                "N_m3u8DL-RE".to_string()
            } else {
                diag
            }
        };
        let error = TaskError::new("未找到输出文件：{detail}").with_param("detail", detail);
        step.set_error(error.clone());
        task.main_step = step;
        task.sync_steps();
        task.update_status();
        return Err(error);
    }
    step.set_status(TaskStatus::Completed);
    task.main_step = step;
    task.sync_steps();
    task.update_status();
    Ok(())
}

fn write_vimeo_source(task: &M3U8Task, config: &M3U8Config) -> Result<String, TaskError> {
    let client =
        crate::engines::ghost::configure_ghost_client(reqwest::blocking::Client::builder())
            .timeout(std::time::Duration::from_secs(
                config.request_timeout.clamp(5, 600) as u64,
            ))
            .build()
            .map_err(|error| TaskError::new(error.to_string()))?;
    let mut request = client.get(&task.url);
    for (key, value) in &task.main_step.headers {
        request = request.header(key, value);
    }
    let response = request
        .send()
        .map_err(|error| TaskError::new(error.to_string()))?
        .error_for_status()
        .map_err(|error| TaskError::new(error.to_string()))?;
    let playlist_url = response.url().to_string();
    let body = response
        .text()
        .map_err(|error| TaskError::new(error.to_string()))?;
    let files = super::m3u8_vimeo::build_vimeo_files(&body, &playlist_url)?;
    let folder = task.part_path().join("vimeo");
    super::m3u8_vimeo::write_vimeo_files(&folder, &files)
        .map_err(|error| TaskError::new(error.to_string()))?;
    Ok(crate::engines::ghost::m3u8_task::to_posix_path(
        &folder.join("master.m3u8"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_diagnostic_matches_upstream_cases() {
        let output = "22:17:47.595 INFO : N_m3u8DL-RE (Beta version) 20260628\n22:17:48.730 WARN : Response status code does not indicate success: 403 (Forbidden). (1/10)\n22:17:50.235 INFO : Loading URL: http://example.com\n22:17:51.306 WARN : Response status code does not indicate success: 403 (Forbidden). (2/10)\n";
        assert_eq!(
            parse_diagnostic(output),
            "Response status code does not indicate success: 403 (Forbidden). (2/10)"
        );
        assert_eq!(
            parse_diagnostic(
                "22:17:48.730 WARN : some warning\n22:18:00.000 ERROR: ffmpeg not found\n"
            ),
            "ffmpeg not found"
        );
        assert_eq!(
            parse_diagnostic("22:18:14.893 WARN : 403 (Forbidden). (10/10)\nUnhandled exception: System.Exception: Failed\n ---> System.Net.Http.HttpRequestException: 403\n   at System.Net.Http.EnsureSuccessStatusCode()\n"),
            "403 (Forbidden). (10/10)"
        );
        let glued = "22:18:14.893 WARN : 403 (Forbidden). (10/10)Unhandled exception: System.Exception: Failed\n ---> System.Net.Http.HttpRequestException: 403\n";
        assert!(parse_diagnostic(glued).contains("403 (Forbidden). (10/10)"));
        let glued_logs = "21:47:26.100 WARN : Muxing to output.MUX.mp4".to_string()
            + "21:47:26.120 WARN : Cleaning files..."
            + "21:47:26.121 WARN : Rename to output.mp4"
            + "21:47:26.125 INFO : Done";
        assert_eq!(parse_diagnostic(&glued_logs), "Rename to output.mp4");
    }

    #[test]
    fn parse_error_matches_upstream_error_hints() {
        let cases = [
            ("Response status code does not indicate success: 403 (Forbidden). (10/10)", "服务器拒绝了请求"),
            ("Response status code does not indicate success: 404 (Not Found). (3/10)", "资源不存在"),
            ("Response status code does not indicate success: 500 (Internal Server Error). (1/10)", "服务器返回了错误"),
            ("No such host is known. (1/10)", "无法解析域名"),
            ("Connection refused (1/10)", "连接被拒绝"),
            ("The request was canceled due to the configured HttpClient.Timeout (1/10)", "连接超时"),
            ("The SSL connection could not be established (1/10)", "SSL 连接失败"),
            ("Proxy connection failed", "代理连接失败"),
            ("Upstream timeout", "连接超时"),
        ];
        for (line, expected) in cases {
            let output = format!("22:18:00.000 WARN : {line}\n");
            let error = parse_error(&output, 1, true).unwrap();
            assert!(
                error.message.contains(expected),
                "{line} => {}",
                error.message
            );
        }
        let error = parse_error("22:18:00.000 ERROR: some unknown error\n", 1, true).unwrap();
        assert!(error.message.contains("进程异常退出"));
        assert_eq!(error.params.get("detail").unwrap(), "some unknown error");
        assert_eq!(error.params.get("code").unwrap(), "1");
        let error = parse_error("22:18:14.893 WARN : Response status code does not indicate success: 403 (Forbidden). (10/10)\nUnhandled exception: System.Exception: Failed\n ---> System.Net.Http.HttpRequestException: 403\n   at System.Net.Http.EnsureSuccessStatusCode()\n", 1, true).unwrap();
        assert!(error.params["detail"].contains("403 (Forbidden). (10/10)"));
        let unsupported = "17:07:01.414 INFO : 状, ANSI色\n17:07:01.419 INFO : N_m3u8DL-RE (Beta version) 20260628\n17:07:01.419 INFO : URL: https://example.com/index.m3u8\nUnhandled exception: System.NotSupportedException: garbled text\n   at N_m3u8DL_RE.Parser.StreamExtractor.LoadSourceFromText(String) + 0x282\n   at System.CommandLine.Invocation.InvocationPipeline.<InvokeAsync>d__0.MoveNext()\n";
        let error = parse_error(unsupported, 1, true).unwrap();
        assert!(error.message.contains("不是有效的播放列表"));
        assert_eq!(error.params["detail"], "garbled text");
        let missing = "17:07:01.414 INFO : N_m3u8DL-RE (Beta version) 20260628\nUnhandled exception: System.IO.FileNotFoundException: ffmpeg not found, please download at: https://ffmpeg.org\n   at N_m3u8DL_RE.Program.<DoWorkAsync>d__3.MoveNext()\n";
        assert!(parse_error(missing, 1, true)
            .unwrap()
            .message
            .contains("缺少依赖程序"));
        let unhandled = "17:07:01.414 INFO : N_m3u8DL-RE started\nUnhandled exception: System.Exception: something went wrong\n   at SomeNamespace.SomeMethod()\n";
        assert_eq!(
            parse_error(unhandled, 1, true).unwrap().params["detail"],
            "something went wrong"
        );
        assert!(parse_error("19:18:15.736 INFO : Done\n", 0, true).is_none());
    }

    #[test]
    fn parse_error_handles_zero_exit_mux_failure_and_encryption() {
        let mux = "20:18:50.025 WARN : v.zh.srt20:18:50.025 WARN : Muxing to v.MUX.mp420:18:50.053 WARN : [sost#0:4 @ 00000202c7921e80] Unknown encoder 'mov_text'20:18:50.053 WARN : Error opening output files: Encoder not found20:18:50.056 ERROR: Mux failed20:18:50.056 ERROR: Failed";
        let error = parse_error(mux, 0, true).unwrap();
        assert!(error.message.contains("合并音视频失败"));
        assert_eq!(
            error.params["detail"],
            "Error opening output files: Encoder not found"
        );

        let generic = "20:18:49.000 WARN : Segment count mismatch\n20:18:50.056 ERROR: Failed\n";
        let error = parse_error(generic, 0, true).unwrap();
        assert!(error.message.contains("下载失败"));
        assert_eq!(error.params["detail"], "Segment count mismatch");
        let bare = "20:18:50.056 ERROR : Failed\n";
        let error = parse_error(bare, 0, true).unwrap();
        assert_eq!(error.params["detail"], "N_m3u8DL-RE");

        let selected = "12:00:00.100 INFO : Selected streams:\n12:00:00.101 INFO : Vid *CENC 1920x1080 | 6000 Kbps | avc1.640028\n12:00:05.000 INFO : Done\n";
        assert!(parse_error(selected, 0, false)
            .unwrap()
            .message
            .contains("流受加密保护"));
        assert!(parse_error(selected, 0, true).is_none());
        let unselected = "12:00:00.050 INFO : Vid *CENC 1920x1080 | 6000 Kbps | avc1.640028\n12:00:00.051 INFO : Aud 192 Kbps | en | mp4a.40.2\n12:00:00.100 INFO : Selected streams:\n12:00:00.101 INFO : Aud 192 Kbps | en | mp4a.40.2\n12:00:05.000 INFO : Done\n";
        assert!(parse_error(unselected, 0, false).is_none());
        let zh_tw = "12:00:00.100 INFO : 已選擇的流:\n12:00:00.101 INFO : Vid *CENC 1920x1080 | 6000 Kbps | avc1.640028\n12:00:05.000 INFO : Done\n";
        assert!(parse_error(zh_tw, 0, false)
            .unwrap()
            .message
            .contains("流受加密保护"));
        for marker in ["*SAMPLE_AES", "*SAMPLE_AES_CTR"] {
            let output = format!("12:00:00.100 INFO : Selected streams:\n12:00:00.101 INFO : Vid {marker} 1920x1080 | 6000 Kbps | avc1.640028\n12:00:05.000 INFO : Done\n");
            assert!(parse_error(&output, 0, false).is_some());
            assert!(parse_error(&output, 0, true).is_none());
        }
    }

    #[test]
    fn decode_text_matches_upstream() {
        let text = "22:00:00.000 INFO : 二进制合并中... ━━━ X 上的测试";
        assert_eq!(decode_text(text.as_bytes(), "gbk"), text);
        let gbk =
            "21:47:26.120 WARN : Rename to (1) X 上的 Alexey Fateev：“https t.co FkpOOsDFNI”.mp4";
        let (encoded, _, _) = encoding_rs::GBK.encode(gbk);
        assert_eq!(decode_text(&encoded, "gbk"), gbk);
        assert!(
            decode_text(&[0xff, 0xfe, b'h', b'e', b'l', b'l', b'o'], "utf-8").contains("hello")
        );
    }

    #[test]
    fn hms_and_decryption_key_helpers() {
        assert_eq!(to_hms(-1), "00:00:00");
        assert_eq!(to_hms(3661), "01:01:01");
        assert!(is_valid_decryption_key("abc"));
        assert!(is_valid_decryption_key("kid:key"));
        assert!(!is_valid_decryption_key(""));
        assert!(!is_valid_decryption_key(" :key"));
        assert!(!is_valid_decryption_key("kid: "));
        assert_eq!(to_bool(true), "true");
    }

    #[test]
    fn trim_subtitle_handles_srt_and_vtt() {
        let srt =
            "1\n00:00:01,000 --> 00:00:03,000\nhello\n\n2\n00:00:04,500 --> 00:00:06,000\nworld\n";
        let trimmed = trim_subtitle(srt, 2, 5);
        assert_eq!(
            trimmed,
            "1\n00:00:00,000 --> 00:00:01,000\nhello\n\n2\n00:00:02,500 --> 00:00:03,000\nworld\n"
        );
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nHi\n\nNOTE keep\nstill note\n\n00:00:10.000 --> 00:00:11.000\nBye\n";
        let trimmed = trim_subtitle(vtt, 1, 5);
        assert!(trimmed
            .starts_with("WEBVTT\n\nNOTE keep\nstill note\n\n00:00:00.000 --> 00:00:01.500\nHi\n"));
        assert!(!trimmed.contains("Bye"));
        assert_eq!(parse_cue_millis("01:02:03,004"), 3723004);
        assert_eq!(format_cue_millis(3723004, ","), "01:02:03,004");
    }

    #[test]
    fn progress_parsing_matches_upstream_patterns() {
        let mut step = M3U8TaskStep::new(1);
        let mut size = 1;
        step.parse_output_line(
            "12:34:56.000 INFO : 3/10 45.6% 1.50MB/3.00MB 2.00MBps",
            &mut size,
            true,
        );
        assert_eq!(step.progress, 45.6);
        assert_eq!(size, 3 * 1024 * 1024);
        assert_eq!(step.received_bytes, (1.5 * 1024.0 * 1024.0) as u64);
        assert_eq!(step.speed, 2 * 1024 * 1024);

        let mut live = M3U8TaskStep::new(1);
        live.task_is_live = true;
        live.parse_output_line(
            "12:00:00.000 INFO : 00h01m02s/00h10m00s 2/5 Recording 30% 128.0KBps",
            &mut size,
            false,
        );
        assert_eq!(live.live_elapsed, "00h01m02s");
        assert_eq!(live.live_status, "Recording");
        assert_eq!(live.progress, 30.0);
        assert_eq!(live.speed, 128 * 1024);

        live.parse_output_line(
            "12:00:00.000 INFO : 00h01m02s/00h10m00s 2.5MB 2/5 Waiting -",
            &mut size,
            false,
        );
        assert_eq!(live.live_status, "Waiting");
        assert_eq!(live.speed, 0);
    }

    #[test]
    fn command_builder_includes_transfer_track_range_live_and_mux_flags() {
        let config = M3U8Config {
            thread_count: 12,
            retry_count: 4,
            request_timeout: 30,
            ad_keyword: "ad".to_string(),
            should_omit_date_info: true,
            should_allow_hls_multi_ext_map: true,
            decryption_engine: "MP4Decrypt".to_string(),
            decryption_binary_path: PathBuf::from("/opt/mp4decrypt"),
            ..Default::default()
        };
        let mut step = M3U8TaskStep::new(1);
        step.task_name = "video.mp4".to_string();
        step.output_folder = PathBuf::from("/downloads");
        step.part_path = PathBuf::from("/downloads/video.mp4.ghd");
        step.select_video = "res=1080".to_string();
        step.select_audio = "best".to_string();
        step.decryption_keys = vec!["kid:key".to_string(), "bad: ".to_string()];
        step.decryption_key_file = "/keys.txt".to_string();
        step.mux_imports = vec!["mime_type=video_mp4:file.mp4".to_string()];
        let args = step.build_command(
            "https://example/a.m3u8",
            "http://gd:x@127.0.0.1:9",
            &config,
            "/usr/bin/ffmpeg",
            10,
            30,
            100,
        );
        assert_eq!(args[0], "https://example/a.m3u8");
        assert!(args.contains(&"--thread-count=12".to_string()));
        assert!(args.contains(&"--ad-keyword=ad".to_string()));
        assert!(args.contains(&"--custom-proxy=http://gd:x@127.0.0.1:9".to_string()));
        assert!(args.contains(&"--ffmpeg-binary-path=/usr/bin/ffmpeg".to_string()));
        assert!(args.contains(&"--decryption-engine=MP4DECRYPT".to_string()));
        assert!(args.contains(&"--decryption-binary-path=/opt/mp4decrypt".to_string()));
        assert!(args.contains(&"--key=kid:key".to_string()));
        assert!(!args.iter().any(|a| a.contains("bad: ")));
        assert!(args.contains(&"--key-text-file=/keys.txt".to_string()));
        assert!(args.contains(&"--select-video=res=1080".to_string()));
        assert!(args.contains(&"--select-audio=best".to_string()));
        assert!(args.contains(&"--custom-range=00:00:10-00:00:30".to_string()));
        assert!(args.contains(&"--mux-after-done=format=mp4:muxer=ffmpeg".to_string()));
        assert!(args.contains(&"--mux-import=mime_type=video_mp4:file.mp4".to_string()));

        let mut live = M3U8TaskStep::new(1);
        live.task_is_live = true;
        live.task_name = "rec.ts".to_string();
        live.record_limit = "01:00:00".to_string();
        live.select_video = "none".to_string();
        live.select_audio = "none".to_string();
        let config = M3U8Config::default();
        let args = live.build_command("u", "", &config, "", 0, 0, 0);
        assert!(args.contains(&"--drop-video=for=all".to_string()));
        assert!(args.contains(&"--drop-audio=for=all".to_string()));
        assert!(args.contains(&"--live-real-time-merge=true".to_string()));
        assert!(args.contains(&"--live-pipe-mux=true".to_string()));
        assert!(args.contains(&"--live-record-limit=01:00:00".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("--mux-after-done")));
        assert!(!args.iter().any(|a| a.starts_with("--custom-range")));
    }

    #[test]
    fn legacy_track_and_subtitle_matching() {
        let track = to_legacy_media_track(
            &json!({"width": 1920, "height": 1080, "codecs": "avc1", "frameRate": 30, "bandwidth": 5000}),
        );
        assert_eq!(track.selector, "res=\"^1920x1080$\"");
        assert_eq!(track.label, "1920×1080 · avc1 · 30fps");
        let mut sub1 = M3U8SubtitleStep::new(2);
        sub1.language = "zh-CN".to_string();
        let mut sub2 = M3U8SubtitleStep::new(3);
        sub2.language = "en".to_string();
        sub2.name = "English".to_string();
        let mut sub3 = M3U8SubtitleStep::new(4);
        sub3.name = "cc".to_string();
        assert_eq!(
            match_default_subtitles("zh; en", &[sub1.clone(), sub2.clone(), sub3]),
            vec!["zh-CN", "en"]
        );
        assert!(match_default_subtitles("", std::slice::from_ref(&sub1)).is_empty());
        assert_eq!(sub1.key(), "zh-CN");
    }

    #[test]
    fn task_name_time_range_and_track_selection_invariants() {
        let streams = vec![MediaTrack {
            selector: "v1080".into(),
            label: "1080".into(),
            bandwidth: 1000,
        }];
        let audios = vec![MediaTrack {
            selector: "a1".into(),
            label: "a1".into(),
            bandwidth: 100,
        }];
        let mut task = M3U8Task::new(
            "video.mp4",
            "https://e/a.m3u8",
            PathBuf::from("/downloads"),
            false,
            120,
            streams,
            audios,
            DrmInfo::default(),
        );
        assert_eq!(task.name, "video.mp4");
        assert_eq!(task.base_name, "video.mp4");
        task.set_name("Renamed.m3u8");
        assert_eq!(task.name, "Renamed.mp4");
        task.set_time_range(10, 30);
        assert_eq!(task.name, "Renamed [00m10s-00m30s].mp4");
        assert_eq!(task.base_name, "Renamed.mp4");
        task.set_time_range(0, 0);
        assert_eq!(task.name, "Renamed.mp4");
        task.set_name("other.mkv");
        assert_eq!(task.name, "other.mkv");

        let mut options = HashMap::new();
        options.insert("selectAudio".to_string(), json!("none"));
        options.insert("selectVideo".to_string(), json!("none"));
        task.set_options(&options);
        assert_eq!(task.main_step.select_video, "best");
        assert_eq!(task.main_step.select_audio, "none");

        let mut no_audio = M3U8Task::new(
            "v.mp4",
            "u",
            PathBuf::from("/tmp"),
            false,
            10,
            vec![MediaTrack {
                selector: "best".into(),
                label: "b".into(),
                bandwidth: 0,
            }],
            vec![],
            DrmInfo::default(),
        );
        let mut options = HashMap::new();
        options.insert("selectVideo".to_string(), json!("none"));
        no_audio.set_options(&options);
        assert_eq!(no_audio.main_step.select_video, "best");

        assert!(task.to_draft_summary("LIVE").starts_with("02:00 · ~"));
        assert!(!task.has_decryption_key());
        task.main_step.decryption_keys = vec!["kid:key".to_string()];
        assert!(task.has_decryption_key());
    }

    #[cfg(unix)]
    fn write_fake_binary(dir: &Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("N_m3u8DL-RE");
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    #[test]
    fn run_main_step_reports_missing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = M3U8Task::new(
            "video.mp4".to_string(),
            "https://example/a.m3u8".to_string(),
            dir.path().to_path_buf(),
            false,
            10,
            vec![],
            vec![],
            DrmInfo::default(),
        );
        let runtime = super::super::m3u8_config::M3U8Runtime::new(dir.path()).with_path("");
        let error = run_main_step(
            &mut task,
            &runtime,
            &M3U8Config::default(),
            "",
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(error.to_string().contains("N_m3u8DL-RE 未安装"));
        assert_eq!(task.main_step.status, TaskStatus::Failed);
        assert_eq!(task.status, TaskStatus::Failed);
    }

    #[cfg(unix)]
    #[test]
    fn run_main_step_parses_progress_moves_output_and_marks_completed() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
for a in "$@"; do
  case "$a" in
    --save-dir=*) dir="${a#--save-dir=}" ;;
  esac
done
mkdir -p "$dir"
echo "12:00:00.000 INFO : 5/10 50.0% 2.00MB/4.00MB 1.00MBps"
printf 'finished-video' > "$dir/output.mp4"
echo "12:00:01.000 INFO : Done"
exit 0
"#;
        let binary = write_fake_binary(dir.path(), script);
        let mut task = M3U8Task::new(
            "video.mp4".to_string(),
            "https://example/a.m3u8".to_string(),
            dir.path().to_path_buf(),
            false,
            10,
            vec![],
            vec![],
            DrmInfo::default(),
        );
        let runtime = super::super::m3u8_config::M3U8Runtime::new(dir.path()).with_path(binary);
        let mut hook_calls = 0usize;
        let mut hook_total = 0u64;
        let mut hook = |_step: &M3U8TaskStep, size: u64| {
            hook_calls += 1;
            hook_total = size;
        };
        run_main_step_with_progress(
            &mut task,
            &runtime,
            &M3U8Config::default(),
            "",
            Arc::new(AtomicBool::new(false)),
            Some(&mut hook),
        )
        .unwrap();
        assert!(hook_calls >= 1);
        assert_eq!(hook_total, 4 * 1024 * 1024);
        assert_eq!(task.main_step.status, TaskStatus::Completed);
        assert_eq!(task.status, TaskStatus::Completed);
        assert_eq!(task.main_step.progress, 100.0);
        assert_eq!(task.main_step.received_bytes, 2 * 1024 * 1024);
        assert_eq!(
            std::fs::read(task.output_folder.join("video.mp4")).unwrap(),
            b"finished-video"
        );
        assert!(task.file_size >= 14);
    }

    #[cfg(unix)]
    #[test]
    fn run_main_step_maps_zero_exit_mux_failure_to_failed_status() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
echo "12:00:00.000 WARN : Segment count mismatch"
echo "12:00:01.000 ERROR: Mux failed"
exit 0
"#;
        let binary = write_fake_binary(dir.path(), script);
        let mut task = M3U8Task::new(
            "video.mp4".to_string(),
            "https://example/a.m3u8".to_string(),
            dir.path().to_path_buf(),
            false,
            10,
            vec![],
            vec![],
            DrmInfo::default(),
        );
        let runtime = super::super::m3u8_config::M3U8Runtime::new(dir.path()).with_path(binary);
        let error = run_main_step(
            &mut task,
            &runtime,
            &M3U8Config::default(),
            "",
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(error.message.contains("合并音视频失败"));
        assert_eq!(task.main_step.status, TaskStatus::Failed);
        assert_eq!(task.status, TaskStatus::Failed);
    }

    #[cfg(unix)]
    #[test]
    fn run_main_step_cancel_sets_paused_for_vod_and_completed_for_live() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
exec sleep 30
"#;
        let binary = write_fake_binary(dir.path(), script);
        let runtime = super::super::m3u8_config::M3U8Runtime::new(dir.path()).with_path(binary);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = cancel.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(250));
            cancel_thread.store(true, Ordering::SeqCst);
        });
        let mut task = M3U8Task::new(
            "video.mp4".to_string(),
            "https://example/a.m3u8".to_string(),
            dir.path().to_path_buf(),
            false,
            10,
            vec![],
            vec![],
            DrmInfo::default(),
        );
        let started = std::time::Instant::now();
        run_main_step(&mut task, &runtime, &M3U8Config::default(), "", cancel).unwrap();
        canceller.join().unwrap();
        assert!(started.elapsed().as_secs() < 5);
        assert_eq!(task.main_step.status, TaskStatus::Paused);
        assert_eq!(task.status, TaskStatus::Paused);

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = cancel.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(250));
            cancel_thread.store(true, Ordering::SeqCst);
        });
        let mut live = M3U8Task::new(
            "rec.ts".to_string(),
            "https://example/live.m3u8".to_string(),
            dir.path().to_path_buf(),
            true,
            0,
            vec![],
            vec![],
            DrmInfo::default(),
        );
        run_main_step(&mut live, &runtime, &M3U8Config::default(), "", cancel).unwrap();
        canceller.join().unwrap();
        assert_eq!(live.main_step.status, TaskStatus::Completed);
        assert_eq!(live.status, TaskStatus::Completed);
    }
}
