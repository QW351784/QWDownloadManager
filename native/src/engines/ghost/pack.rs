//! 逐行移植自 Ghost Downloader 3 `features/http_pack/pack.py`
//! （commit 1161a95 / http_pack 1.2.6，GPL-3.0，按 AGPL-3.0-or-later 兼容方式移植，
//! 保留上游版权）。
//!
//! 保留：偏移 Range 探测（`bytes=1-1`）、200 且长度未知/为 1 时的 `bytes=0-0` 回退探测、
//! Content-Range/Content-Length 解析、Content-Disposition（含 `filename*` RFC 2231/5987）、
//! Content-Location、URL 查询参数 `response-content-disposition`、最终 URL 路径回退文件名、
//! Content-Type 扩展名补全与时间戳回退名、`buildStep`/`buildTask` 字段映射、
//! `HttpParser` 的 HTTP 匹配与可下载后缀被动匹配。
//! 差异：Python `mimetypes.guess_extension` 换固定常见 MIME 表；请求头身份过滤复用
//! `HttpTaskStep::client_identity`；忽略 Qt 选项卡片构建（属于界面层）。

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use url::Url;

use super::filesystem::to_safe_filename;
use super::http::{HttpTaskStep, UNKNOWN};
use super::task::{
    to_task_error, RemoteFile, ResourceTaskOptions, Task, TaskError, TaskOptions, TaskStatus,
};

pub const DOWNLOADABLE_EXTENSIONS: &[&str] = &[
    ".mp4",
    ".mkv",
    ".avi",
    ".mov",
    ".wmv",
    ".flv",
    ".webm",
    ".ts",
    ".m2ts",
    ".mp3",
    ".flac",
    ".wav",
    ".aac",
    ".ogg",
    ".m4a",
    ".wma",
    ".opus",
    ".zip",
    ".rar",
    ".7z",
    ".tar",
    ".gz",
    ".bz2",
    ".xz",
    ".zst",
    ".exe",
    ".msi",
    ".dmg",
    ".deb",
    ".rpm",
    ".appimage",
    ".pkg",
    ".iso",
    ".img",
    ".pdf",
    ".epub",
    ".apk",
    ".ipa",
];

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn range_total(headers: &HashMap<String, String>) -> i64 {
    let cr = headers
        .get("content-range")
        .map(String::as_str)
        .unwrap_or("");
    let Some((_, total)) = cr.rsplit_once('/') else {
        return UNKNOWN;
    };
    if total.is_empty() || total == "*" {
        return UNKNOWN;
    }
    match total.parse::<i64>() {
        Ok(size) if size > 0 => size,
        _ => UNKNOWN,
    }
}

fn body_length(headers: &HashMap<String, String>) -> i64 {
    let Some(value) = headers.get("content-length") else {
        return UNKNOWN;
    };
    match value.trim().parse::<i64>() {
        Ok(length) if length > 0 => length,
        _ => UNKNOWN,
    }
}

fn percent_decode(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

fn strip_name_quotes(value: &str) -> String {
    value
        .trim()
        .trim_matches(|c| c == '"' || c == '\'' || c == ' ')
        .to_string()
}

/// 解析 Content-Disposition 的参数（大小写不敏感，支持带引号值与 `filename*` 编码）。
fn parse_content_disposition(header: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();
    let mut rest = header;
    // 跳过主值（例如 attachment）
    if let Some((_, tail)) = rest.split_once(';') {
        rest = tail;
    } else {
        return params;
    }
    let bytes = rest.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index] == b';' || bytes[index].is_ascii_whitespace()) {
            index += 1;
        }
        let key_start = index;
        while index < bytes.len() && bytes[index] != b'=' && bytes[index] != b';' {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] == b';' {
            continue;
        }
        let key = rest[key_start..index].trim().to_ascii_lowercase();
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let value;
        if index < bytes.len() && bytes[index] == b'"' {
            index += 1;
            let mut raw = String::new();
            while index < bytes.len() {
                let ch = bytes[index] as char;
                if ch == '\\' && index + 1 < bytes.len() {
                    raw.push(bytes[index + 1] as char);
                    index += 2;
                    continue;
                }
                index += 1;
                if ch == '"' {
                    break;
                }
                raw.push(ch);
            }
            value = raw;
        } else {
            let value_start = index;
            while index < bytes.len() && bytes[index] != b';' {
                index += 1;
            }
            value = rest[value_start..index].trim().to_string();
        }
        // 同一 key 只保留首次（对应 email.Message.get_params 的顺序）。
        params.entry(key).or_insert(value);
    }
    params
}

/// 对应 Python `email.utils.collapse_rfc2231_value` 的常见形态：
/// `UTF-8''percent-encoded` / `charset'lang'value`。
pub(crate) fn collapse_rfc2231_value(value: &str) -> String {
    let parts: Vec<&str> = value.splitn(3, '\'').collect();
    if parts.len() == 3 {
        let charset = parts[0].to_ascii_lowercase();
        let decoded = percent_decode(parts[2]);
        if charset == "utf-8" || charset == "utf8" || charset.is_empty() {
            return decoded;
        }
        if let Some(encoding) = encoding_rs::Encoding::for_label(charset.as_bytes()) {
            let (text, _, _) = encoding.decode(decoded.as_bytes());
            return text.into_owned();
        }
        return decoded;
    }
    percent_decode(value)
}

pub(crate) fn disposition_filename(header: &str) -> String {
    let params = parse_content_disposition(header);
    let raw = params
        .get("filename")
        .or_else(|| params.get("filename*"))
        .cloned()
        .unwrap_or_default();
    strip_name_quotes(&collapse_rfc2231_value(&raw))
}

fn url_basename(raw: &str) -> String {
    let path = match Url::parse(raw) {
        Ok(url) => url.path().to_string(),
        Err(_) => {
            // content-location 可能是相对路径
            raw.split(['?', '#']).next().unwrap_or("").to_string()
        }
    };
    let clean = path.split(';').next().unwrap_or(&path);
    clean
        .rsplit('/')
        .next()
        .map(percent_decode)
        .unwrap_or_default()
}

fn response_content_disposition_name(final_url: &str) -> Option<String> {
    let url = Url::parse(final_url).ok()?;
    let raw = url
        .query_pairs()
        .find(|(key, _)| key == "response-content-disposition")
        .map(|(_, value)| value.into_owned())?;
    let lower = raw.to_ascii_lowercase();
    let needle = "filename=";
    let start = lower.find(needle)?;
    let mut value = raw[start + needle.len()..].trim_start();
    if let Some(rest) = value.strip_prefix('"').or_else(|| value.strip_prefix('\'')) {
        let quote = value.chars().next().unwrap();
        let end = rest.find(quote).unwrap_or(rest.len());
        value = &rest[..end];
    } else {
        let end = value.find([';', ' ', '\'']).unwrap_or(value.len());
        value = &value[..end];
    }
    let name = strip_name_quotes(&percent_decode(value));
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// 对应 Python `mimetypes.guess_extension` 的常见内容类型。
pub fn guess_extension(content_type: &str) -> Option<&'static str> {
    Some(match content_type {
        "video/mp4" => ".mp4",
        "video/x-matroska" => ".mkv",
        "video/x-msvideo" => ".avi",
        "video/quicktime" => ".mov",
        "video/x-ms-wmv" => ".wmv",
        "video/x-flv" => ".flv",
        "video/webm" => ".webm",
        "video/mp2t" => ".ts",
        "audio/mpeg" => ".mp3",
        "audio/flac" | "audio/x-flac" => ".flac",
        "audio/wav" | "audio/x-wav" => ".wav",
        "audio/aac" => ".aac",
        "audio/ogg" => ".ogg",
        "audio/mp4" => ".m4a",
        "audio/x-ms-wma" => ".wma",
        "audio/opus" => ".opus",
        "application/zip" => ".zip",
        "application/vnd.rar" => ".rar",
        "application/x-7z-compressed" => ".7z",
        "application/x-tar" => ".tar",
        "application/gzip" | "application/x-gzip" => ".gz",
        "application/x-bzip2" => ".bz2",
        "application/x-xz" => ".xz",
        "application/zstd" => ".zst",
        "application/x-msdownload" | "application/x-msdos-program" => ".exe",
        "application/x-msi" => ".msi",
        "application/pdf" => ".pdf",
        "application/epub+zip" => ".epub",
        "application/vnd.android.package-archive" => ".apk",
        "application/x-iso9660-image" => ".iso",
        "application/x-debian-package" => ".deb",
        "application/x-rpm" => ".rpm",
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "text/plain" => ".txt",
        "text/html" => ".html",
        "application/json" => ".json",
        "application/octet-stream" => ".bin",
        _ => return None,
    })
}

/// 对应 `features/http_pack/pack.py::probe`。
pub fn probe(options: &TaskOptions) -> Result<RemoteFile, TaskError> {
    let mut template = HttpTaskStep::new(0);
    template.url = options.url.clone();
    template.headers = options.headers.clone();
    template.client_profile = options.client_profile.clone();
    template.user_agent = options.user_agent.clone();
    template.subworker_count = options.subworker_count;
    let (filtered_headers, identity_ua) = template.client_identity();

    let mut builder = crate::engines::ghost::configure_ghost_client(Client::builder())
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(30))
        .redirect(Policy::limited(10));
    if !identity_ua.is_empty() {
        builder = builder.user_agent(identity_ua);
    }
    let client = builder.build().map_err(|error| to_task_error(&error))?;

    let request = |range_value: &str| -> Result<(u16, HashMap<String, String>, String), TaskError> {
        let mut req = client.get(&options.url);
        for (key, value) in &filtered_headers {
            if key.eq_ignore_ascii_case("accept-encoding")
                || key.eq_ignore_ascii_case("range")
                || key.eq_ignore_ascii_case("user-agent")
            {
                continue;
            }
            req = req.header(key.as_str(), value.as_str());
        }
        req = req.header("accept-encoding", "identity");
        if !range_value.is_empty() {
            req = req.header("range", range_value);
        }
        let response = req.send().map_err(|error| to_task_error(&error))?;
        let status = response.status().as_u16();
        if !matches!(status, 200 | 206 | 416) {
            return Err(TaskError::new("服务器返回了错误（{status}）").with_param("status", status));
        }
        let mut headers = HashMap::new();
        for (key, value) in response.headers() {
            headers.insert(
                key.as_str().to_ascii_lowercase(),
                value.to_str().unwrap_or("").to_string(),
            );
        }
        let final_url = response.url().to_string();
        Ok((status, headers, final_url))
    };

    let (status_code, response_headers, final_url) = request("bytes=1-1")?;
    let mut file_size = range_total(&response_headers);
    let mut can_use_range = status_code == 206 && response_headers.contains_key("content-range");

    if !can_use_range {
        file_size = body_length(&response_headers);
        if status_code == 200 && matches!(file_size, UNKNOWN | 1) {
            let (fb_status, fb_headers, _) = request("bytes=0-0")?;
            let fb_size = range_total(&fb_headers);
            if fb_status == 206 && fb_headers.contains_key("content-range") {
                file_size = fb_size;
                can_use_range = true;
            } else if file_size == UNKNOWN {
                file_size = body_length(&fb_headers);
                if file_size == UNKNOWN && fb_status == 416 {
                    file_size = range_total(&fb_headers);
                }
            }
        }
    }

    let mut name = response_headers
        .get("content-disposition")
        .map(|value| disposition_filename(value))
        .unwrap_or_default();
    if name.is_empty() {
        if let Some(location) = response_headers.get("content-location") {
            name = url_basename(location);
        }
    }
    if name.is_empty() {
        if let Some(value) = response_content_disposition_name(&final_url) {
            name = value;
        }
    }
    if name.is_empty() {
        let path = Url::parse(&final_url)
            .map(|url| url.path().to_string())
            .unwrap_or_default();
        if path.contains('/') {
            let clean_path = path.split(';').next().unwrap_or(&path);
            name = percent_decode(clean_path.rsplit('/').next().unwrap_or(""));
        }
    }

    let content_type = response_headers
        .get("content-type")
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    let standard_ext = if content_type.is_empty() {
        ""
    } else {
        guess_extension(&content_type).unwrap_or("")
    };
    if name.is_empty() {
        name = format!("file_{}{}", now_nanos(), standard_ext);
    } else if !name.contains('.') && !standard_ext.is_empty() {
        name.push_str(standard_ext);
    }
    let fallback = format!("file_{}", now_nanos());
    let name = to_safe_filename(&name, &fallback, 200);

    let last_modified = response_headers
        .get("last-modified")
        .cloned()
        .unwrap_or_default();
    Ok(RemoteFile::new(
        name,
        file_size.max(0) as u64,
        can_use_range,
        last_modified,
        content_type,
    ))
}

/// 对应 `features/http_pack/pack.py::buildStep`。
pub fn build_step(
    step_index: i32,
    url: &str,
    options: &TaskOptions,
    file: Option<&RemoteFile>,
) -> HttpTaskStep {
    let mut step = HttpTaskStep::new(step_index);
    step.url = url.to_string();
    step.file_size = file.map(|file| file.file_size as i64).unwrap_or(0);
    step.headers = options.headers.clone();
    step.client_profile = options.client_profile.clone();
    step.user_agent = options.user_agent.clone();
    step.subworker_count = options.subworker_count;
    step.can_use_range_requests = file.map(|f| f.can_use_range_requests).unwrap_or(false);
    step.last_modified = file.map(|f| f.last_modified.clone()).unwrap_or_default();
    step
}

/// `buildTask` 的 Rust 形态：模型层 `Task` 与执行层 `HttpTaskStep` 分开保存。
#[derive(Clone, Debug)]
pub struct BuiltHttpTask {
    pub task: Task,
    pub step: HttpTaskStep,
}

/// `HttpTask.relink` 可接受的新任务来源：普通 HTTP / GitHub / ZIP / FFmpeg。
/// 对应上游 `if newTask.packId not in {"http", "github", "zip", "ffmpeg"}` 及
/// `type(new) is not HttpTaskStep` 时的字段转换。
pub trait HttpRelinkSource {
    fn http_relink_pack_id(&self) -> &str;
    fn http_relink_url(&self) -> &str;
    fn http_relink_file_size(&self) -> u64;
    fn http_relink_can_use_range(&self) -> bool;
    /// 产出绑定到旧任务前的 `HttpTaskStep`；非 HttpTaskStep 来源在这里按上游转换。
    fn http_relink_step(&self, old_step_index: i32) -> HttpTaskStep;
}

impl HttpRelinkSource for BuiltHttpTask {
    fn http_relink_pack_id(&self) -> &str {
        &self.task.pack_id
    }

    fn http_relink_url(&self) -> &str {
        &self.task.url
    }

    fn http_relink_file_size(&self) -> u64 {
        self.step.file_size.max(0) as u64
    }

    fn http_relink_can_use_range(&self) -> bool {
        self.step.can_use_range_requests
    }

    fn http_relink_step(&self, _old_step_index: i32) -> HttpTaskStep {
        self.step.clone()
    }
}

impl HttpRelinkSource for super::github::GitHubTask {
    fn http_relink_pack_id(&self) -> &str {
        &self.task.pack_id
    }

    fn http_relink_url(&self) -> &str {
        &self.task.url
    }

    fn http_relink_file_size(&self) -> u64 {
        self.step.step.file_size.max(0) as u64
    }

    fn http_relink_can_use_range(&self) -> bool {
        self.step.step.can_use_range_requests
    }

    fn http_relink_step(&self, _old_step_index: i32) -> HttpTaskStep {
        self.step.step.clone()
    }
}

impl HttpRelinkSource for super::zip::ZipTask {
    fn http_relink_pack_id(&self) -> &str {
        &self.task.pack_id
    }

    fn http_relink_url(&self) -> &str {
        &self.task.url
    }

    fn http_relink_file_size(&self) -> u64 {
        self.archive_step.file_size.max(0) as u64
    }

    fn http_relink_can_use_range(&self) -> bool {
        self.archive_step.can_use_range_requests
    }

    fn http_relink_step(&self, old_step_index: i32) -> HttpTaskStep {
        let source = &self.archive_step;
        let mut step = HttpTaskStep::new(old_step_index);
        step.url = source.url.clone();
        step.file_size = source.file_size;
        step.headers = source.headers.clone();
        step.client_profile = source.client_profile.clone();
        step.user_agent = source.user_agent.clone();
        step.subworker_count = source.subworker_count;
        step.can_use_range_requests = source.can_use_range_requests;
        step.last_modified = source.last_modified.clone();
        step
    }
}

impl HttpRelinkSource for super::ffmpeg::FFmpegTask {
    fn http_relink_pack_id(&self) -> &str {
        &self.task.pack_id
    }

    fn http_relink_url(&self) -> &str {
        &self.task.url
    }

    fn http_relink_file_size(&self) -> u64 {
        self.video_step.http.file_size.max(0) as u64
    }

    fn http_relink_can_use_range(&self) -> bool {
        self.video_step.http.can_use_range_requests
    }

    fn http_relink_step(&self, old_step_index: i32) -> HttpTaskStep {
        let source = &self.video_step.http;
        let mut step = HttpTaskStep::new(old_step_index);
        step.url = source.url.clone();
        step.file_size = source.file_size;
        step.headers = source.headers.clone();
        step.client_profile = source.client_profile.clone();
        step.user_agent = source.user_agent.clone();
        step.subworker_count = source.subworker_count;
        step.can_use_range_requests = source.can_use_range_requests;
        step.last_modified = source.last_modified.clone();
        step
    }
}

impl BuiltHttpTask {
    /// 对应上游 `features/http_pack/task.py::HttpTask.relink`：
    /// 仅允许 http/github/zip/ffmpeg 且支持 Range、大小与原任务一致的新链接；
    /// 继承旧步骤状态（运行/失败降为暂停）与进度，保留旧任务名/输出目录，切换到新 URL。
    pub fn relink<T: HttpRelinkSource>(&mut self, new_task: &T) -> Result<(), TaskError> {
        let pack_id = new_task.http_relink_pack_id();
        if !matches!(pack_id, "http" | "github" | "zip" | "ffmpeg") {
            return Err(TaskError::new("该链接不能用于更换"));
        }
        let old_base = self.step.base.clone();
        if !new_task.http_relink_can_use_range() {
            return Err(TaskError::new("该链接不能用于更换"));
        }
        if self.task.file_size == 0 || new_task.http_relink_file_size() != self.task.file_size {
            return Err(TaskError::new("新链接的内容与原任务不同，请重新添加任务"));
        }

        let mut step = new_task.http_relink_step(old_base.step_index);
        step.base.status = if matches!(old_base.status, TaskStatus::Running | TaskStatus::Failed) {
            TaskStatus::Paused
        } else {
            old_base.status
        };
        step.base.error = if step.base.status == TaskStatus::Paused {
            None
        } else {
            old_base.error.clone()
        };
        step.base.progress = old_base.progress;
        step.base.received_bytes = old_base.received_bytes;
        step.base.speed = 0;
        // 上游 `new._bindTask(self)`：输出路径改绑到原任务（原文件名/目录）。
        step.task_output_path = self.task.output_path();
        step.base.output_path = step.output_path().to_string_lossy().into_owned();

        self.step = step;
        self.task.url = new_task.http_relink_url().to_string();
        self.task.pack_id = if pack_id == "github" {
            "github".to_string()
        } else {
            "http".to_string()
        };
        self.task.steps = vec![self.step.base.clone()];
        self.task.update_status();
        Ok(())
    }
}

/// 对应 `features/http_pack/pack.py::buildTask`（options.file 必须已探测）。
pub fn build_task(options: &TaskOptions) -> Result<BuiltHttpTask, TaskError> {
    let file = options
        .file
        .as_ref()
        .ok_or_else(|| TaskError::new("HTTP 任务缺少探测结果"))?;
    let mut task = Task::new(file.name.clone(), options.url.clone(), "http");
    task.file_size = file.file_size;
    task.output_folder = options.output_folder.clone();
    let mut step = build_step(1, &options.url, options, Some(file));
    step.task_output_path = task.output_path();
    step.base.output_path = step.output_path().to_string_lossy().to_string();
    step.base.can_pause = step.can_pause();
    task.steps.push(step.base.clone());
    task.update_status();
    Ok(BuiltHttpTask { task, step })
}

/// 对应 `ResourceTaskOptions` 的 buildTask 名称覆盖。
pub fn build_resource_task(options: &ResourceTaskOptions) -> Result<BuiltHttpTask, TaskError> {
    let file = options
        .base
        .file
        .as_ref()
        .or_else(|| if options.size > 0 { None } else { None });
    let file = match file {
        Some(file) => file.clone(),
        None => {
            if options.size > 0 {
                RemoteFile::new(
                    options.name.clone(),
                    options.size,
                    options.can_use_range_requests,
                    "",
                    "",
                )
            } else {
                let probed = probe(&options.base)?;
                RemoteFile::new(
                    options.name.clone(),
                    probed.file_size,
                    probed.can_use_range_requests,
                    probed.last_modified,
                    probed.content_type,
                )
            }
        }
    };
    let mut name = file.name.clone();
    if !options.name.is_empty() {
        let fallback = format!("file_{}", now_nanos());
        name = to_safe_filename(&options.name, &fallback, 200);
    }
    let mut task = Task::new(name, options.base.url.clone(), "http");
    task.file_size = file.file_size;
    task.output_folder = options.base.output_folder.clone();
    let mut step = build_step(1, &options.base.url, &options.base, Some(&file));
    step.task_output_path = task.output_path();
    step.base.output_path = step.output_path().to_string_lossy().to_string();
    step.base.can_pause = step.can_pause();
    task.steps.push(step.base.clone());
    task.update_status();
    Ok(BuiltHttpTask { task, step })
}

/// 对应 `features/http_pack/pack.py::HttpParser`。
#[derive(Clone, Debug, Default)]
pub struct HttpParser;

impl HttpParser {
    pub const PRIORITY: i32 = 100;

    pub fn new() -> Self {
        Self
    }

    pub fn match_url(&self, url: &str) -> bool {
        Url::parse(url)
            .map(|parsed| {
                matches!(
                    parsed.scheme().to_ascii_lowercase().as_str(),
                    "http" | "https"
                )
            })
            .unwrap_or(false)
    }

    pub fn match_passive(&self, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        if !matches!(
            parsed.scheme().to_ascii_lowercase().as_str(),
            "http" | "https"
        ) {
            return false;
        }
        let path = parsed.path().to_ascii_lowercase();
        DOWNLOADABLE_EXTENSIONS
            .iter()
            .any(|ext| path.ends_with(ext))
    }

    /// `parse`：已探测直接用；`ResourceTaskOptions` 且 name/size 已知则免探测；否则探测。
    pub fn parse(&self, options: &TaskOptions) -> Result<BuiltHttpTask, TaskError> {
        if options.is_probed() {
            return build_task(options);
        }
        let mut probed = options.clone();
        probed.file = Some(probe(options)?);
        build_task(&probed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn serve_once(response: &'static str) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        port
    }

    #[test]
    fn range_probe_parses_size_and_filename() {
        let body = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-1/1234\r\nContent-Disposition: attachment; filename*=UTF-8''%E6%B5%8B%E8%AF%95.mp4\r\nContent-Type: video/mp4\r\n\r\n";
        let port = serve_once(body);
        let options = TaskOptions::new(format!("http://127.0.0.1:{port}/x"));
        let file = probe(&options).unwrap();
        assert_eq!(file.file_size, 1234);
        assert!(file.can_use_range_requests);
        assert_eq!(file.name, "测试.mp4");
        assert_eq!(file.content_type, "video/mp4");
    }

    #[test]
    fn fallback_zero_range_and_content_location_name() {
        let body = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/88\r\nContent-Location: /dir/%E5%8C%85.zip\r\n\r\n";
        let port = serve_once(body);
        let options = TaskOptions::new(format!("http://127.0.0.1:{port}/download?id=1"));
        let file = probe(&options).unwrap();
        assert_eq!(file.file_size, 88);
        assert!(file.can_use_range_requests);
        assert_eq!(file.name, "包.zip");
    }

    #[test]
    fn query_response_content_disposition_wins_before_path() {
        let body = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Type: application/octet-stream\r\n\r\n";
        let port = serve_once(body);
        let options = TaskOptions::new(format!(
            "http://127.0.0.1:{port}/blob?response-content-disposition=attachment%3B%20filename%3D%22real.bin%22"
        ));
        let file = probe(&options).unwrap();
        assert_eq!(file.file_size, 10);
        assert!(!file.can_use_range_requests);
        assert_eq!(file.name, "real.bin");
    }

    #[test]
    fn parser_matches_scheme_and_passive_extensions() {
        let parser = HttpParser::new();
        assert!(parser.match_url("https://example.com/a"));
        assert!(!parser.match_url("ftp://example.com/a"));
        assert!(parser.match_passive("https://example.com/video.MP4?x=1"));
        assert!(!parser.match_passive("https://example.com/page"));
    }

    #[test]
    fn disposition_parser_handles_quotes_and_escapes() {
        let params = parse_content_disposition("attachment; filename=\"a;b\\\"c.txt\"; size=3");
        assert_eq!(params.get("filename").unwrap(), "a;b\"c.txt");
        assert_eq!(params.get("size").unwrap(), "3");
    }

    #[test]
    fn build_step_and_task_fill_all_fields() {
        let mut options = TaskOptions::new("https://example.com/file.bin");
        options.headers.insert("X-Test".into(), "1".into());
        options.subworker_count = 4;
        options.file = Some(RemoteFile::new(
            "file.bin",
            500,
            true,
            "Wed, 01 Jan 2025 00:00:00 GMT",
            "application/octet-stream",
        ));
        let built = build_task(&options).unwrap();
        assert_eq!(built.task.name, "file.bin");
        assert_eq!(built.task.file_size, 500);
        assert_eq!(built.task.pack_id, "http");
        assert_eq!(built.step.base.step_index, 1);
        assert_eq!(built.step.url, "https://example.com/file.bin");
        assert_eq!(built.step.subworker_count, 4);
        assert!(built.step.can_use_range_requests);
        assert_eq!(built.step.last_modified, "Wed, 01 Jan 2025 00:00:00 GMT");
        assert_eq!(built.task.steps.len(), 1);
    }

    fn built_task(url: &str, size: u64, ranges: bool, headers: &[(&str, &str)]) -> BuiltHttpTask {
        let mut options = TaskOptions::new(url);
        options.output_folder = std::path::PathBuf::from("/downloads");
        for (key, value) in headers {
            options.headers.insert((*key).into(), (*value).into());
        }
        options.client_profile = "chrome124".into();
        options.subworker_count = 6;
        options.file = Some(RemoteFile::new(
            "original.bin",
            size,
            ranges,
            "Wed, 01 Jan 2025 00:00:00 GMT",
            "application/octet-stream",
        ));
        build_task(&options).unwrap()
    }

    #[test]
    fn relink_same_file_updates_url_and_inherits_progress() {
        let mut task = built_task("https://old.example/a.bin", 1000, true, &[("X-Old", "1")]);
        task.step.base.status = TaskStatus::Running;
        task.step.base.progress = 42.0;
        task.step.base.received_bytes = 420;
        let new_task = built_task("https://new.example/b.bin", 1000, true, &[("X-New", "2")]);
        task.relink(&new_task).unwrap();
        assert_eq!(task.task.url, "https://new.example/b.bin");
        assert_eq!(task.task.name, "original.bin");
        assert_eq!(
            task.task.output_folder,
            std::path::PathBuf::from("/downloads")
        );
        assert_eq!(task.task.pack_id, "http");
        assert_eq!(task.step.url, "https://new.example/b.bin");
        assert_eq!(
            task.step.headers.get("X-New").map(String::as_str),
            Some("2")
        );
        assert_eq!(task.step.client_profile, "chrome124");
        assert_eq!(task.step.subworker_count, 6);
        assert_eq!(task.step.base.status, TaskStatus::Paused);
        assert_eq!(task.step.base.progress, 42.0);
        assert_eq!(task.step.base.received_bytes, 420);
        assert_eq!(task.step.task_output_path, task.task.output_path());
        assert_eq!(
            task.step.base.output_path,
            task.task.output_path().to_string_lossy()
        );
        assert_eq!(task.task.status, TaskStatus::Paused);
        assert_eq!(task.task.steps[0].status, TaskStatus::Paused);
    }

    #[test]
    fn relink_rejects_size_and_range_and_pack_mismatch() {
        let mut task = built_task("https://old.example/a.bin", 1000, true, &[]);
        let smaller = built_task("https://new.example/a.bin", 500, true, &[]);
        assert_eq!(
            task.relink(&smaller).unwrap_err().message,
            "新链接的内容与原任务不同，请重新添加任务"
        );
        let no_range = built_task("https://new.example/a.bin", 1000, false, &[]);
        assert_eq!(
            task.relink(&no_range).unwrap_err().message,
            "该链接不能用于更换"
        );
        let mut unsupported = built_task("https://new.example/a.bin", 1000, true, &[]);
        unsupported.task.pack_id = "ftp".into();
        assert_eq!(
            task.relink(&unsupported).unwrap_err().message,
            "该链接不能用于更换"
        );
        assert_eq!(task.task.url, "https://old.example/a.bin");
    }
}
