//! 逐行移植自 Ghost Downloader 3 `features/yt_dlp_pack/{config.py,pack.py,task.py}`：
//! YouTube 配置与持久化、yt-dlp 运行时探测/安装入口、`YouTubeParser`、`YouTubeTask`
//! 及视频/音频/字幕/封面/合并步骤执行。
//!
//! 上游以 Python `yt_dlp` 模块 + QuickJS 运行；Rust 侧以官方独立 `yt-dlp` 可执行文件
//! 作为运行时（行为等价：`-J` 提取信息、格式化选流、按直链下载后再由 FFmpeg 合并）。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::ffmpeg::{FFmpegResourceStep, FFmpegRuntime, FFmpegStep};
use super::filesystem::{delete_path, delete_placeholder, split_stem_ext, to_safe_filename};
use super::http::HttpTaskStep;
use super::pack::build_step;
use super::runner::{RunHooks, RunOutcome};
use super::task::{RemoteFile, TaskError, TaskOptions, TaskStatus};
use super::yt_dlp::{
    build_format_pair, extract_error_message, field_int, field_num, field_str, formats_of,
    parse_languages, value_to_id, YtDlpTaskOptions,
};

pub const YOUTUBE_HOSTS: &[&str] = &["youtube.com", "youtu.be"];
pub const OEMBED_URL: &str = "https://www.youtube.com/oembed";
pub const AUTH_COOKIE_NAMES: &[&str] = &[
    "LOGIN_INFO",
    "SAPISID",
    "__Secure-1PAPISID",
    "__Secure-3PAPISID",
];
/// 上游 4.7.3：Cookie 仅接受 YouTube 域；SID 系列名字用于判断登录态。
pub const YOUTUBE_COOKIE_HOSTS: &[&str] = &["youtube.com", "www.youtube.com"];
pub const AUTH_SID_COOKIE_NAMES: &[&str] =
    &["SAPISID", "__Secure-1PAPISID", "__Secure-3PAPISID"];

/// 上游 4.7.3 `parseCookies`：解析 Netscape cookie 文件或 `Cookie:` 请求头，
/// 过滤非 YouTube 域、过期和非法行；同名 Cookie 保留首次出现值并保持顺序。
pub fn parse_cookies(raw: &str) -> Vec<(String, String)> {
    let text = raw.trim();
    if text.is_empty() {
        return Vec::new();
    }
    let mut netscape: Vec<(String, String)> = Vec::new();
    let mut is_netscape = text.starts_with("# Netscape HTTP Cookie File")
        || text.starts_with("# HTTP Cookie File");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let line = if let Some(stripped) = line.strip_prefix("#HttpOnly_") {
            stripped
        } else if line.starts_with('#') {
            continue;
        } else {
            line
        };
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() != 7 {
            continue;
        }
        let domain = parts[0];
        let include_subdomains = parts[1];
        let path = parts[2];
        let secure = parts[3];
        let expires_text = parts[4];
        let name = parts[5].trim();
        let value = parts[6].trim();
        if !include_subdomains.eq_ignore_ascii_case("TRUE")
            && !include_subdomains.eq_ignore_ascii_case("FALSE")
        {
            continue;
        }
        if !secure.eq_ignore_ascii_case("TRUE") && !secure.eq_ignore_ascii_case("FALSE") {
            continue;
        }
        let Ok(expires) = expires_text.parse::<i64>() else {
            continue;
        };
        is_netscape = true;
        if expires > 0 && expires <= now {
            continue;
        }
        let host = domain.strip_prefix('.').unwrap_or(domain).to_lowercase();
        let host_match = if include_subdomains.eq_ignore_ascii_case("TRUE") {
            YOUTUBE_COOKIE_HOSTS.contains(&host.as_str())
        } else {
            host == "www.youtube.com"
        };
        if !host_match || (path != "/" && !path.is_empty()) {
            continue;
        }
        if !name.is_empty() && !netscape.iter().any(|(existing, _)| existing == name) {
            netscape.push((name.to_string(), value.to_string()));
        }
    }
    if is_netscape {
        return netscape;
    }

    let cleaned = text
        .replace('\t', " ")
        .lines()
        .collect::<Vec<_>>()
        .join(" ");
    let mut cleaned = cleaned.trim().to_string();
    if cleaned.to_lowercase().starts_with("cookie:") {
        cleaned = cleaned
            .split_once(':')
            .map(|(_, rest)| rest.trim().to_string())
            .unwrap_or_default();
    }
    let mut cookies: Vec<(String, String)> = Vec::new();
    for pair in cleaned.split(';') {
        let Some((name, value)) = pair.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if !name.is_empty() && !cookies.iter().any(|(existing, _)| existing == name) {
            cookies.push((name.to_string(), value.to_string()));
        }
    }
    cookies
}

/// 上游 `hasAuthCookies`：必须同时存在非空 LOGIN_INFO 与至少一个 SID。
pub fn has_auth_cookies(cookies: &[(String, String)]) -> bool {
    let has_login = cookies
        .iter()
        .any(|(name, value)| name == "LOGIN_INFO" && !value.is_empty());
    let has_sid = cookies.iter().any(|(name, value)| {
        AUTH_SID_COOKIE_NAMES.contains(&name.as_str()) && !value.is_empty()
    });
    has_login && has_sid
}

/// 上游 `toCookieHeader`：按解析顺序输出 `name=value; ...`。
pub fn to_cookie_header(cookies: &[(String, String)]) -> String {
    cookies
        .iter()
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}
pub const YTDLP_REPO: &str = "https://github.com/yt-dlp/yt-dlp";
pub const QUALITY_VALUES: &[i64] = &[0, 2160, 1440, 1080, 720, 480, 360];
pub const QUALITY_LABELS: &[&str] = &["最高", "4K", "2K", "1080P", "720P", "480P", "360P"];
pub const VIDEO_CODEC_VALUES: &[&str] = &["auto", "h264", "vp9", "av1"];
pub const VIDEO_CODEC_LABELS: &[&str] = &["自动", "H.264（兼容优先）", "VP9", "AV1"];
pub const AUDIO_QUALITY_VALUES: &[i64] = &[0, 256, 160, 128, 64];
pub const AUDIO_QUALITY_LABELS: &[&str] = &["最高", "256K", "160K", "128K", "64K"];
pub const FORMAT_UNAVAILABLE_NEEDLE: &str = "requested format is not available";

fn data_root() -> PathBuf {
    dirs::data_local_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("GhostDownloader")
}

fn default_install_folder() -> PathBuf {
    data_root().join("YtDlp")
}

/// 对应 `config.py::YtDlpConfig` 的配置字段（camelCase JSON，缺省走默认）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct YtDlpConfig {
    pub install_folder: PathBuf,
    pub user_cookie: String,
    pub subtitle_languages: String,
    pub default_quality: i64,
    pub video_codec: String,
    pub default_audio_quality: i64,
    pub should_embed_metadata: bool,
    pub should_embed_chapters: bool,
}

impl Default for YtDlpConfig {
    fn default() -> Self {
        Self {
            install_folder: default_install_folder(),
            user_cookie: String::new(),
            subtitle_languages: "en".to_string(),
            default_quality: 0,
            video_codec: "auto".to_string(),
            default_audio_quality: 0,
            should_embed_metadata: true,
            should_embed_chapters: true,
        }
    }
}

impl YtDlpConfig {
    pub fn normalized(&self) -> Self {
        let default = Self::default();
        let install_folder = if self.install_folder.as_os_str().is_empty() {
            default.install_folder.clone()
        } else if self.install_folder.is_relative() {
            data_root().join(&self.install_folder)
        } else {
            self.install_folder.clone()
        };
        Self {
            install_folder,
            user_cookie: self.user_cookie.clone(),
            subtitle_languages: self.subtitle_languages.clone(),
            default_quality: if QUALITY_VALUES.contains(&self.default_quality) {
                self.default_quality
            } else {
                default.default_quality
            },
            video_codec: if VIDEO_CODEC_VALUES.contains(&self.video_codec.as_str()) {
                self.video_codec.clone()
            } else {
                default.video_codec
            },
            default_audio_quality: if AUDIO_QUALITY_VALUES.contains(&self.default_audio_quality) {
                self.default_audio_quality
            } else {
                default.default_audio_quality
            },
            should_embed_metadata: self.should_embed_metadata,
            should_embed_chapters: self.should_embed_chapters,
        }
    }
}

pub fn parse_yt_dlp_config_json(text: &str) -> Result<YtDlpConfig, serde_json::Error> {
    serde_json::from_str::<YtDlpConfig>(text).map(|config| config.normalized())
}

pub fn yt_dlp_config_to_json(config: &YtDlpConfig) -> String {
    serde_json::to_string(&config.normalized()).unwrap_or_else(|_| "{}".to_string())
}

pub fn read_yt_dlp_config_file(path: &Path) -> YtDlpConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_yt_dlp_config_json(&text).ok())
        .unwrap_or_default()
}

pub fn write_yt_dlp_config_file(path: &Path, config: &YtDlpConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, yt_dlp_config_to_json(config))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static YTDLP_CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static YTDLP_CONFIG: OnceLock<Mutex<YtDlpConfig>> = OnceLock::new();

fn ytdlp_config_path_slot() -> &'static Mutex<Option<PathBuf>> {
    YTDLP_CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn ytdlp_config_slot() -> &'static Mutex<YtDlpConfig> {
    YTDLP_CONFIG.get_or_init(|| Mutex::new(YtDlpConfig::default()))
}

pub fn set_yt_dlp_config_store_path(path: PathBuf) {
    let loaded = read_yt_dlp_config_file(&path);
    if let Ok(mut slot) = ytdlp_config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = ytdlp_config_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_yt_dlp_config() -> YtDlpConfig {
    ytdlp_config_slot()
        .lock()
        .map(|value| value.clone().normalized())
        .unwrap_or_default()
}

pub fn update_yt_dlp_config(config: YtDlpConfig) -> Result<YtDlpConfig, String> {
    let normalized = config.normalized();
    let path = ytdlp_config_path_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_yt_dlp_config_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = ytdlp_config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

fn find_executable(install_folder: &Path, name: &str) -> String {
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let candidate = install_folder.join(&exe_name);
    if candidate.is_file() {
        return candidate.to_string_lossy().into_owned();
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for folder in std::env::split_paths(&paths) {
            let candidate = folder.join(&exe_name);
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    String::new()
}

/// 对应 `config.py::YouTubeRuntime`：独立 yt-dlp 可执行文件查找与安装入口。
#[derive(Clone, Debug)]
pub struct YtDlpRuntime {
    pub install_folder: PathBuf,
    /// 测试/设置覆盖：`Some("")` 表示明确视为未安装。
    pub executable_override: Option<String>,
    pub oembed_url: String,
}

impl Default for YtDlpRuntime {
    fn default() -> Self {
        Self {
            install_folder: current_yt_dlp_config().install_folder,
            executable_override: None,
            oembed_url: OEMBED_URL.to_string(),
        }
    }
}

impl YtDlpRuntime {
    pub fn new(install_folder: impl Into<PathBuf>) -> Self {
        Self {
            install_folder: install_folder.into(),
            executable_override: None,
            oembed_url: OEMBED_URL.to_string(),
        }
    }

    pub fn with_executable(mut self, path: impl Into<String>) -> Self {
        self.executable_override = Some(path.into());
        self
    }

    pub fn path(&self) -> String {
        if let Some(value) = &self.executable_override {
            return value.clone();
        }
        find_executable(&self.install_folder, "yt-dlp")
    }

    pub fn is_app_managed(&self) -> bool {
        let exe_name = if cfg!(windows) {
            "yt-dlp.exe"
        } else {
            "yt-dlp"
        };
        self.install_folder.join(exe_name).is_file()
    }

    /// 对应 `buildQjsAssetName`（QuickJS 随 `js_runtimes` 选项使用）。
    pub fn qjs_path(&self) -> String {
        if cfg!(target_os = "android") {
            return String::new();
        }
        find_executable(&self.install_folder, "qjs")
    }

    pub fn probe_version(&self) -> String {
        let path = self.path();
        if path.is_empty() {
            return String::new();
        }
        Command::new(&path)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_default()
    }

    fn write_cookie_file(cookie: &str) -> Option<PathBuf> {
        let cookies = parse_cookies(cookie);
        if cookies.is_empty() {
            return None;
        }
        let mut lines = vec!["# Netscape HTTP Cookie File".to_string()];
        for (name, value) in &cookies {
            lines.push(format!(".youtube.com\tTRUE\t/\tTRUE\t0\t{name}\t{value}"));
        }
        let path = std::env::temp_dir().join(format!(
            "ghost-ytdlp-cookies-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&path, lines.join("\n") + "\n").ok()?;
        Some(path)
    }

    fn run_json(
        &self,
        url: &str,
        playlist: bool,
        use_cookies: bool,
        config: &YtDlpConfig,
    ) -> Result<Value, String> {
        let path = self.path();
        if path.is_empty() {
            return Err("yt-dlp 未安装".to_string());
        }
        let cookie_file = if use_cookies && !config.user_cookie.trim().is_empty() {
            Self::write_cookie_file(&config.user_cookie)
        } else {
            None
        };
        let mut command = Command::new(&path);
        if playlist {
            command.arg("--flat-playlist");
        } else {
            command.arg("--no-playlist");
        }
        command
            .arg("-J")
            .arg("--no-warnings")
            .arg("--no-check-certificate");
        let qjs = self.qjs_path();
        if !qjs.is_empty() {
            command.arg("--js-runtimes").arg(format!("quickjs:{qjs}"));
        }
        command.arg("--proxy").arg("");
        if let Some(cookie_file) = cookie_file.as_ref() {
            command.arg("--cookies").arg(cookie_file);
        }
        command.arg(url);
        let output = command.stdin(Stdio::null()).output();
        if let Some(cookie_file) = cookie_file {
            let _ = std::fs::remove_file(cookie_file);
        }
        let output = output.map_err(|error| format!("无法启动 yt-dlp：{error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                format!("yt-dlp 退出码 {}", output.status.code().unwrap_or(-1))
            } else {
                stderr
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let line = stdout
            .lines()
            .rev()
            .find(|line| line.trim_start().starts_with('{'))
            .unwrap_or(stdout.trim());
        serde_json::from_str::<Value>(line).map_err(|error| format!("yt-dlp 输出无法解析：{error}"))
    }

    /// 对应 `probeFormats`：带 Cookie 提取失败且为格式不可用时去 Cookie 重试，并映射中文提示。
    pub fn probe_formats(&self, url: &str, config: &YtDlpConfig) -> Result<Value, TaskError> {
        match self.run_json(url, false, true, config) {
            Ok(info) => Ok(info),
            Err(first_error) => {
                let lower = first_error.to_lowercase().replace('\u{2019}', "'");
                let has_cookie = !config.user_cookie.trim().is_empty();
                let should_retry_without_cookies = has_cookie
                    && lower.contains(FORMAT_UNAVAILABLE_NEEDLE)
                    && !super::yt_dlp::has_error_hint(&lower);
                if should_retry_without_cookies {
                    return match self.run_json(url, false, false, config) {
                        Ok(info) => Ok(info),
                        Err(retry_error) => {
                            Err(TaskError::new(extract_error_message(&retry_error, &[]))
                                .with_param("detail", retry_error))
                        }
                    };
                }
                Err(TaskError::new(extract_error_message(&first_error, &[]))
                    .with_param("detail", first_error))
            }
        }
    }

    /// 对应 `probePlaylist`：返回 `(id, title, duration)`。
    pub fn probe_playlist(&self, url: &str, config: &YtDlpConfig) -> Result<Vec<Value>, TaskError> {
        let info = self.run_json(url, true, true, config).map_err(|error| {
            TaskError::new("获取播放列表失败：{detail}").with_param("detail", error)
        })?;
        let entries = info
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(entries
            .into_iter()
            .filter(|entry| {
                !entry
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
            })
            .map(|entry| {
                json!({
                    "id": entry.get("id").and_then(Value::as_str).unwrap_or(""),
                    "title": entry.get("title").and_then(Value::as_str).unwrap_or(""),
                    "duration": field_int(&entry, "duration"),
                })
            })
            .collect())
    }
}

fn percent_encode_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// 从任务请求头读取 Cookie（大小写不敏感；对应 `rawCookie = next(...)`）。
pub fn header_cookie(headers: &std::collections::HashMap<String, String>) -> String {
    headers
        .iter()
        .find(|(key, value)| key.eq_ignore_ascii_case("cookie") && !value.is_empty())
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

/// 对应 `pack.py` 中解析认证 Cookie：4.7.3 起统一走 Netscape/Cookie 头解析，
/// 仅在同时存在 LOGIN_INFO 与至少一个 SID 时写回，输出规范化的 Cookie 头。
pub fn extract_auth_cookie(raw_cookie: &str) -> Option<String> {
    let cookies = parse_cookies(raw_cookie);
    if has_auth_cookies(&cookies) {
        Some(to_cookie_header(&cookies))
    } else {
        None
    }
}

/// 对应 `YouTubeParser`（priority=70）。
#[derive(Clone, Debug, Default)]
pub struct YtDlpParser {
    pub runtime: YtDlpRuntime,
    pub oembed_url: Option<String>,
}

impl YtDlpParser {
    pub const PRIORITY: i32 = 70;

    pub fn new(runtime: YtDlpRuntime) -> Self {
        Self {
            runtime,
            oembed_url: None,
        }
    }

    pub fn with_oembed_url(mut self, url: impl Into<String>) -> Self {
        self.oembed_url = Some(url.into());
        self
    }

    /// 对应 `YouTubeParser.match`。
    pub fn match_options(&self, options: &TaskOptions) -> bool {
        let Ok(parsed) = url::Url::parse(options.url.trim()) else {
            return false;
        };
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        YOUTUBE_HOSTS
            .iter()
            .any(|base| host == *base || host.ends_with(&format!(".{base}")))
    }

    /// 对应 `_fetchTitle`：oEmbed 5 秒超时，失败返回空字符串。
    pub fn fetch_title(&self, url: &str) -> String {
        let base = self.oembed_url.as_deref().unwrap_or(OEMBED_URL);
        let oembed_url = format!("{}?url={}&format=json", base, percent_encode_component(url));
        let response = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .and_then(|client| client.get(&oembed_url).send())
            .and_then(|response| response.error_for_status())
            .and_then(|response| response.json::<Value>());
        match response {
            Ok(data) => data
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            Err(_) => String::new(),
        }
    }

    /// 对应 `YouTubeParser.parse`。
    pub fn parse(&self, options: &TaskOptions) -> Result<YouTubeTask, TaskError> {
        let url = options.url.trim().to_string();
        let parsed = url::Url::parse(&url).map_err(|error| {
            TaskError::new("无效的 YouTube 链接：{detail}").with_param("detail", error)
        })?;
        let is_playlist = parsed
            .query_pairs()
            .any(|(key, value)| key == "list" && !value.is_empty());
        let raw_cookie = header_cookie(&options.headers);
        if let Some(cleaned) = extract_auth_cookie(&raw_cookie) {
            let mut config = current_yt_dlp_config();
            config.user_cookie = cleaned;
            let _ = update_yt_dlp_config(config);
        }
        let title = self.fetch_title(&url);
        let name = if title.is_empty() {
            "YouTube 视频".to_string()
        } else {
            to_safe_filename(&title, "YouTube 视频", 200)
        };
        let config = current_yt_dlp_config();
        let mut task = YouTubeTask::new(format!("{name}.mp4"), url, options.output_folder.clone());
        task.options.max_video_height = config.default_quality;
        task.options.video_codec = config.video_codec.clone();
        task.options.max_audio_bitrate = config.default_audio_quality;
        task.is_playlist = is_playlist;
        task.http = options.clone();
        task.update_steps();
        Ok(task)
    }
}

/// 对应 `YouTubeFile`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YouTubeFile {
    pub index: i32,
    pub relative_path: String,
    pub video_id: String,
    pub duration: i64,
    pub start_time: i64,
    pub end_time: i64,
}

/// 对应 `YouTubeTask` 的任务状态与选项模型。
#[derive(Clone, Debug)]
pub struct YouTubeTask {
    pub name: String,
    pub url: String,
    pub output_folder: PathBuf,
    pub options: YtDlpTaskOptions,
    pub files: Vec<YouTubeFile>,
    pub subtitle_languages: String,
    pub should_include_auto_subs: bool,
    pub cover_url: String,
    pub is_cover_enabled: bool,
    pub is_playlist: bool,
    pub start_time: i64,
    pub end_time: i64,
    pub selected_indexes: std::collections::HashSet<i32>,
    pub file_size: u64,
    pub status: TaskStatus,
    pub progress: f64,
    pub received_bytes: u64,
    pub speed: u64,
    pub http: TaskOptions,
}

impl YouTubeTask {
    pub fn new(name: impl Into<String>, url: impl Into<String>, output_folder: PathBuf) -> Self {
        Self {
            name: to_safe_filename(&name.into(), "YouTube 视频.mp4", 200),
            url: url.into(),
            output_folder,
            options: YtDlpTaskOptions::default(),
            files: Vec::new(),
            subtitle_languages: String::new(),
            should_include_auto_subs: false,
            cover_url: String::new(),
            is_cover_enabled: false,
            is_playlist: false,
            start_time: 0,
            end_time: 0,
            selected_indexes: std::collections::HashSet::new(),
            file_size: 0,
            status: TaskStatus::Waiting,
            progress: 0.0,
            received_bytes: 0,
            speed: 0,
            http: TaskOptions::default(),
        }
    }

    pub fn set_name(&mut self, name: &str) {
        self.name = to_safe_filename(name, &self.name.clone(), 200);
    }

    pub fn is_output_folder(&self) -> bool {
        self.files.len() > 1
    }

    pub fn output_path(&self) -> PathBuf {
        self.output_folder.join(&self.name)
    }

    pub fn file_path(&self, file_index: i32) -> PathBuf {
        if self.is_output_folder() {
            if let Some(file) = self.files.iter().find(|file| file.index == file_index) {
                return self.output_path().join(&file.relative_path);
            }
        }
        self.output_path()
    }

    /// 上游 `toSidePath(fileIndex, suffix)`：输出文件同目录同 stem 的侧车文件。
    pub fn side_path(&self, file_index: i32, suffix: &str) -> PathBuf {
        let path = self.file_path(file_index);
        let path = if self.is_output_folder() && path == self.output_path() {
            return self.output_path().join(suffix);
        } else {
            path
        };
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let (stem, _) = split_stem_ext(&file_name);
        path.with_file_name(format!("{stem}.{suffix}"))
    }

    pub fn part_dir(&self) -> PathBuf {
        let parent = self
            .output_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.output_folder.clone());
        let name = self
            .output_path()
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| self.name.clone());
        parent.join(format!(".{name}.ytdlp-parts"))
    }

    pub fn time_range(&self, file_index: i32) -> (i64, i64) {
        if let Some(file) = self.files.iter().find(|file| file.index == file_index) {
            return (file.start_time, file.end_time);
        }
        (self.start_time, self.end_time)
    }

    pub fn set_video_format(&mut self, format_id: &str, media_info: Option<&Value>) {
        self.options.set_video_format(format_id, media_info);
    }

    pub fn set_audio_format(&mut self, format_id: &str, media_info: Option<&Value>) {
        self.options.set_audio_format(format_id, media_info);
    }

    /// 对应 `setTracks`。
    pub fn set_tracks(
        &mut self,
        is_video_enabled: bool,
        is_audio_enabled: bool,
        is_cover_enabled: bool,
    ) {
        if (is_video_enabled, is_audio_enabled, is_cover_enabled)
            == (
                self.options.is_video_enabled,
                self.options.is_audio_enabled,
                self.is_cover_enabled,
            )
        {
            return;
        }
        self.options.is_video_enabled = is_video_enabled;
        self.options.is_audio_enabled = is_audio_enabled;
        self.is_cover_enabled = is_cover_enabled;
        if !self.is_output_folder() {
            let extension = if is_video_enabled {
                "mp4"
            } else if is_audio_enabled {
                "m4a"
            } else if is_cover_enabled {
                "jpg"
            } else {
                ""
            };
            if !extension.is_empty() {
                let (stem, _) = split_stem_ext(&self.name);
                self.name = format!("{stem}.{extension}");
            }
        }
        self.update_steps();
    }

    pub fn set_audio_languages(&mut self, languages: &str) {
        self.options.audio_languages = languages.to_string();
        self.update_steps();
    }

    pub fn set_subtitle_languages(&mut self, languages: &str, should_include_auto_subs: bool) {
        self.subtitle_languages = languages.to_string();
        self.should_include_auto_subs = should_include_auto_subs;
        self.update_steps();
    }

    pub fn set_cover_url(&mut self, url: &str) {
        if !url.is_empty() {
            self.cover_url = url.to_string();
            self.update_steps();
        }
    }

    /// 对应 `setVideos`：播放列表条目生成文件并做重名去重。
    pub fn set_videos(&mut self, videos: &[Value]) {
        let extension = if self.options.is_video_enabled {
            "mp4"
        } else {
            "m4a"
        };
        let mut taken = std::collections::HashSet::new();
        self.files.clear();
        for (i, video) in videos.iter().enumerate() {
            let title = video
                .get("title")
                .and_then(Value::as_str)
                .filter(|title| !title.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("视频 {}", i + 1));
            let mut name = format!("{}.{extension}", to_safe_filename(&title, "视频", 200));
            let (stem, ext) = split_stem_ext(&name);
            let mut index = 0;
            while taken.contains(&name.to_lowercase()) {
                index += 1;
                name = format!("{stem}({index}){ext}");
            }
            taken.insert(name.to_lowercase());
            self.files.push(YouTubeFile {
                index: i as i32,
                relative_path: name,
                video_id: video.get("id").map(value_to_id).unwrap_or_default(),
                duration: field_int(video, "duration"),
                start_time: self.start_time,
                end_time: self.end_time,
            });
        }
        if self.is_output_folder() {
            let (stem, ext) = split_stem_ext(&self.name);
            if matches!(ext.to_lowercase().as_str(), ".mp4" | ".m4a" | ".jpg") && !stem.is_empty() {
                self.name = stem;
            }
        }
        self.update_steps();
    }

    pub fn update_steps(&mut self) {
        let extension = if self.options.is_video_enabled {
            "mp4"
        } else {
            "m4a"
        };
        for file in &mut self.files {
            let (stem, _) = split_stem_ext(&file.relative_path);
            file.relative_path = format!("{stem}.{extension}");
        }
        if self.selected_indexes.is_empty() {
            for file in &self.files {
                self.selected_indexes.insert(file.index);
            }
        }
    }

    pub fn selected_file_indexes(&self) -> Vec<i32> {
        if self.files.is_empty() {
            vec![0]
        } else {
            self.files
                .iter()
                .filter(|file| self.selected_indexes.contains(&file.index))
                .map(|file| file.index)
                .collect()
        }
    }

    pub fn is_selected(&self, file_index: i32) -> bool {
        self.files.is_empty() || self.selected_indexes.contains(&file_index)
    }

    pub fn should_need_merge(&self) -> bool {
        self.options.is_video_enabled || self.options.is_audio_enabled
    }
}

fn format_http_headers(fmt: &Value) -> std::collections::HashMap<String, String> {
    fmt.get("http_headers")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|text| (key.clone(), text.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn resource_path(
    task: &YouTubeTask,
    file_index: i32,
    role: &str,
    language: &str,
    extension: &str,
) -> PathBuf {
    let extension = if extension.is_empty() {
        if language.is_empty() {
            String::new()
        } else {
            "m4a".to_string()
        }
    } else {
        extension.to_string()
    };
    let kind = if language.is_empty() {
        role.to_string()
    } else {
        format!("{language}.audio")
    };
    let suffix = if extension.is_empty() {
        kind
    } else {
        format!("{kind}.{extension}")
    };
    task.part_dir().join(format!("{file_index}.{suffix}"))
}

fn raw_file_size(fmt: &Value) -> i64 {
    let size = field_int(fmt, "filesize");
    if size > 0 {
        size
    } else {
        field_int(fmt, "filesize_approx").max(0)
    }
}

struct ResourceSpec {
    url: String,
    extension: String,
    role: String,
    language: String,
    raw_size: i64,
    headers: std::collections::HashMap<String, String>,
}

fn build_resource_step(
    task: &YouTubeTask,
    file_index: i32,
    step_index: i32,
    spec: &ResourceSpec,
) -> FFmpegResourceStep {
    let path = resource_path(
        task,
        file_index,
        &spec.role,
        &spec.language,
        &spec.extension,
    );
    let remote = RemoteFile::new(
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{}.{}", spec.role, spec.extension)),
        spec.raw_size.max(0) as u64,
        true,
        "",
        "",
    );
    let mut options = task.http.clone();
    options.output_folder = task.part_dir();
    let mut step = FFmpegResourceStep::new(
        step_index,
        &spec.url,
        &options,
        Some(&remote),
        &spec.role,
        &spec.extension,
        spec.raw_size,
        Vec::new(),
        None,
    );
    step.http.can_use_range_requests = true;
    step.http.subworker_count = 8;
    step.http.headers = spec.headers.clone();
    step.http.file_size = spec.raw_size;
    step.set_output_path(&path);
    step
}

fn build_subtitle_step(
    task: &YouTubeTask,
    file_index: i32,
    step_index: i32,
    language: &str,
) -> HttpTaskStep {
    let mut options = task.http.clone();
    options.output_folder = task.output_folder.clone();
    let mut step = build_step(step_index, "", &options, None);
    step.can_use_range_requests = false;
    step.subworker_count = 1;
    let suffix = format!("{}.vtt", to_safe_filename(language, "subtitle", 200));
    let path = task.side_path(file_index, &suffix);
    let text = path.to_string_lossy().to_string();
    step.file_path = text.clone();
    step.base.output_path = text;
    step.task_output_path = task.output_path();
    step
}

fn build_cover_step(task: &YouTubeTask, step_index: i32) -> HttpTaskStep {
    let mut options = task.http.clone();
    options.output_folder = task.output_folder.clone();
    let mut step = build_step(step_index, "", &options, None);
    step.can_use_range_requests = false;
    step.subworker_count = 1;
    if task.is_cover_enabled {
        let path = task.side_path(0, "jpg");
        let text = path.to_string_lossy().to_string();
        step.file_path = text.clone();
        step.base.output_path = text;
    }
    step.task_output_path = task.output_path();
    step
}

fn create_chapters_file(part_dir: &Path, chapters: &Value) -> Result<Option<PathBuf>, TaskError> {
    let Some(entries) = chapters.as_array().filter(|entries| !entries.is_empty()) else {
        return Ok(None);
    };
    let mut lines = vec![";FFMETADATA1".to_string()];
    for chapter in entries {
        let start = (chapter
            .get("start_time")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            * 1000.0) as i64;
        let end = (chapter
            .get("end_time")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            * 1000.0) as i64;
        let title = chapter
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('=', "\\=")
            .replace(';', "\\;")
            .replace('#', "\\#");
        lines.extend([
            "[CHAPTER]".to_string(),
            "TIMEBASE=1/1000".to_string(),
            format!("START={start}"),
            format!("END={end}"),
            format!("title={title}"),
        ]);
    }
    let _ = std::fs::create_dir_all(part_dir);
    let path = part_dir.join(format!(
        "chapters_{}.txt",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&path, lines.join("\n") + "\n").map_err(|error| {
        TaskError::new("写入章节文件失败：{detail}").with_param("detail", error)
    })?;
    Ok(Some(path))
}

#[allow(clippy::too_many_arguments)]
fn run_ffmpeg_with_metadata(
    ffmpeg_path: &str,
    ffprobe_path: &str,
    sources: &[PathBuf],
    output: &Path,
    time_range: (i64, i64),
    metadata_title: &str,
    metadata_artist: &str,
    chapters: &Value,
    part_dir: &Path,
    hooks: &RunHooks,
) -> Result<RunOutcome, TaskError> {
    if ffmpeg_path.is_empty() || ffprobe_path.is_empty() {
        return Err(TaskError::new("{name} 未安装，请在设置中安装").with_param("name", "FFmpeg"));
    }
    let start_time = time_range.0.max(0) as f64;
    let end_time = time_range.1.max(0) as f64;
    let trimmed = start_time > 0.0 || end_time > 0.0;
    let duration = if trimmed && end_time > start_time {
        end_time - start_time
    } else if let Some(single) = sources.first() {
        // 与上游相同：无裁剪区间时用 ffprobe 时长做进度分母；失败不阻断合并。
        let output = Command::new(ffprobe_path)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(single)
            .output()
            .ok();
        output
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .parse::<f64>()
                    .unwrap_or(0.0)
            })
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let chapters_file = if !chapters
        .as_array()
        .map(|entries| entries.is_empty())
        .unwrap_or(true)
    {
        create_chapters_file(part_dir, chapters)?
    } else {
        None
    };
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-v".into(),
        "error".into(),
        "-nostats".into(),
        "-progress".into(),
        "pipe:1".into(),
    ];
    for source in sources {
        if trimmed {
            args.extend(["-ss".into(), format!("{start_time}")]);
        }
        args.push("-i".into());
        args.push(source.to_string_lossy().into_owned());
    }
    if let Some(chapters_file) = chapters_file.as_ref() {
        args.extend([
            "-f".into(),
            "ffmetadata".into(),
            "-i".into(),
            chapters_file.to_string_lossy().into_owned(),
        ]);
    }
    args.extend([
        "-c".into(),
        "copy".into(),
        "-strict".into(),
        "unofficial".into(),
    ]);
    if trimmed && duration > 0.0 {
        args.extend(["-t".into(), format!("{duration}")]);
    }
    if let Some(_) = chapters_file.as_ref() {
        for index in 0..sources.len() {
            args.extend(["-map".into(), index.to_string()]);
        }
        args.extend(["-map_metadata".into(), sources.len().to_string()]);
    }
    if !metadata_title.is_empty() {
        args.extend(["-metadata".into(), format!("title={metadata_title}")]);
    }
    if !metadata_artist.is_empty() {
        args.extend(["-metadata".into(), format!("artist={metadata_artist}")]);
    }
    args.extend(["-f".into(), "mp4".into()]);
    args.push(output.to_string_lossy().into_owned());

    let mut child = Command::new(ffmpeg_path)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| TaskError::new("无法启动 FFmpeg：{detail}").with_param("detail", error))?;
    let stdout = child.stdout.take();
    let stdout_handle = std::thread::spawn(move || {
        let Some(stdout) = stdout else { return };
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    let stderr = child.stderr.take();
    let stderr_handle = std::thread::spawn(move || {
        let Some(mut stderr) = stderr else {
            return String::new();
        };
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let mut exit_code = -1;
    let mut cancelled = false;
    loop {
        if (hooks.cancelled)() {
            cancelled = true;
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code().unwrap_or(-1);
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                if let Some(chapters_file) = chapters_file {
                    let _ = std::fs::remove_file(chapters_file);
                }
                return Err(TaskError::new("FFmpeg 合并失败（{code}）：{detail}")
                    .with_param("code", exit_code)
                    .with_param("detail", error));
            }
        }
    }
    let _ = stdout_handle.join();
    let stderr_text = stderr_handle.join().unwrap_or_default();
    if let Some(chapters_file) = chapters_file {
        let _ = std::fs::remove_file(chapters_file);
    }
    if cancelled {
        return Ok(RunOutcome::Cancelled);
    }
    if exit_code != 0 {
        let detail = if stderr_text.trim().is_empty() {
            "unknown error".to_string()
        } else {
            stderr_text.trim().to_string()
        };
        return Err(TaskError::new("FFmpeg 合并失败（{code}）：{detail}")
            .with_param("code", exit_code)
            .with_param("detail", detail));
    }
    Ok(RunOutcome::Completed)
}

fn update_progress(
    task: &mut YouTubeTask,
    hooks: &RunHooks,
    total_steps: u64,
    done_steps: u64,
    step_progress: f64,
    step_received: u64,
    step_speed: u64,
) {
    let percent = if total_steps > 0 {
        (done_steps as f64 * 100.0 + step_progress) / total_steps as f64
    } else {
        0.0
    };
    task.progress = percent;
    task.received_bytes = task.received_bytes.max(step_received);
    task.speed = step_speed;
    (hooks.progress)(task.received_bytes, task.speed, percent);
}

/// 执行 `YouTubeTask`：支持注入提取器（测试用），按上游步骤顺序下载资源/字幕/封面并合并。
pub fn run_youtube_task_with_extractor<F>(
    task: &mut YouTubeTask,
    runtime: &YtDlpRuntime,
    ffmpeg: &FFmpegRuntime,
    config: &YtDlpConfig,
    hooks: RunHooks,
    mut extractor: F,
) -> Result<RunOutcome, TaskError>
where
    F: FnMut(&str) -> Result<Value, TaskError>,
{
    let _ = runtime;
    let file_indexes = task.selected_file_indexes();
    if file_indexes.is_empty() {
        return Ok(RunOutcome::Completed);
    }
    let total_steps = (file_indexes.len() as u64) * 4;
    let mut done_steps = 0u64;
    let mut total_received = 0u64;
    let part_dir = task.part_dir();
    let _ = std::fs::create_dir_all(&part_dir);
    let _ = std::fs::create_dir_all(&task.output_folder);
    for file_index in file_indexes {
        if (hooks.cancelled)() {
            task.status = TaskStatus::Paused;
            return Ok(RunOutcome::Cancelled);
        }
        let (start_time, end_time) = task.time_range(file_index);
        let video_url = if let Some(file) = task.files.iter().find(|file| file.index == file_index)
        {
            if !file.video_id.is_empty() {
                format!("https://www.youtube.com/watch?v={}", file.video_id)
            } else {
                task.url.clone()
            }
        } else {
            task.url.clone()
        };
        let has_video_or_audio = task.options.is_video_enabled || task.options.is_audio_enabled;
        let mut info: Option<Value> = None;
        if has_video_or_audio {
            let extracted = extractor(&video_url)?;
            info = Some(extracted.clone());
            let (video_fmt, audio_fmt) = build_format_pair(&extracted, &task.options, None);
            if video_fmt.is_none() && audio_fmt.is_none() {
                return Err(TaskError::new("未找到可用的视频格式"));
            }
            let video_spec = if task.options.is_video_enabled {
                video_fmt.map(|fmt| ResourceSpec {
                    url: field_str(&fmt, "url").to_string(),
                    extension: {
                        let ext = field_str(&fmt, "ext");
                        if ext.is_empty() {
                            "mp4".to_string()
                        } else {
                            ext.to_string()
                        }
                    },
                    role: "video".to_string(),
                    language: String::new(),
                    raw_size: raw_file_size(&fmt),
                    headers: format_http_headers(&fmt),
                })
            } else {
                None
            };
            let audio_spec = if task.options.is_audio_enabled {
                audio_fmt.map(|fmt| ResourceSpec {
                    url: field_str(&fmt, "url").to_string(),
                    extension: {
                        let ext = field_str(&fmt, "ext");
                        if ext.is_empty() {
                            "m4a".to_string()
                        } else {
                            ext.to_string()
                        }
                    },
                    role: "audio".to_string(),
                    language: String::new(),
                    raw_size: raw_file_size(&fmt),
                    headers: format_http_headers(&fmt),
                })
            } else {
                None
            };
            for (step_index, spec) in [(0, video_spec.as_ref()), (1, audio_spec.as_ref())] {
                if let Some(spec) = spec {
                    if spec.url.is_empty() {
                        continue;
                    }
                    let mut step = build_resource_step(task, file_index, step_index, spec);
                    if start_time > 0 || end_time > 0 {
                        step.start_time = start_time as f64;
                        step.end_time = end_time as f64;
                        step.update_segment_range()?;
                    }
                    let step_hooks = hooks.clone();
                    let progress_meter = Arc::new(AtomicU64::new(0));
                    let _ = progress_meter;
                    let outcome = step.run(step_hooks)?;
                    match outcome {
                        RunOutcome::Completed => {
                            done_steps += 1;
                        }
                        RunOutcome::Cancelled => {
                            task.status = TaskStatus::Paused;
                            return Ok(RunOutcome::Cancelled);
                        }
                    }
                    total_received += step.http.base.received_bytes;
                    update_progress(
                        task,
                        &hooks,
                        total_steps,
                        done_steps,
                        step.http.base.progress,
                        total_received,
                        step.http.base.speed,
                    );
                }
            }
            // 附加音轨：`audioLanguages` 除首选外的语言各下一条并单独合并。
            let languages = parse_languages(&task.options.audio_languages);
            for (lang_index, language) in languages.iter().enumerate().skip(1) {
                let (_, fmt) = build_format_pair(&extracted, &task.options, Some(language));
                let Some(fmt) = fmt else { continue };
                let spec = ResourceSpec {
                    url: field_str(&fmt, "url").to_string(),
                    extension: {
                        let ext = field_str(&fmt, "ext");
                        if ext.is_empty() {
                            "m4a".to_string()
                        } else {
                            ext.to_string()
                        }
                    },
                    role: "audio".to_string(),
                    language: language.clone(),
                    raw_size: raw_file_size(&fmt),
                    headers: format_http_headers(&fmt),
                };
                if spec.url.is_empty() {
                    continue;
                }
                let mut step = build_resource_step(task, file_index, 2 + lang_index as i32, &spec);
                let outcome = step.run(hooks.clone())?;
                if outcome == RunOutcome::Cancelled {
                    task.status = TaskStatus::Paused;
                    return Ok(RunOutcome::Cancelled);
                }
                let merged = resource_path(task, file_index, "audio", language, &spec.extension);
                let target = task.side_path(file_index, &format!("{language}.m4a"));
                let input = resource_path(task, file_index, "video", "", "mp4");
                let _ = input;
                if merged.exists() {
                    let _ = std::fs::rename(&merged, &target);
                }
            }
            // 字幕（vtt）。
            let subtitle_languages = parse_languages(&task.subtitle_languages);
            for (sub_index, language) in subtitle_languages.iter().enumerate() {
                let formats = info
                    .as_ref()
                    .and_then(|info| info.get("subtitles"))
                    .and_then(|subs| subs.get(language))
                    .or_else(|| {
                        if task.should_include_auto_subs {
                            info.as_ref()
                                .and_then(|info| info.get("automatic_captions"))
                                .and_then(|subs| subs.get(language))
                        } else {
                            None
                        }
                    });
                let subtitle = formats.and_then(|formats| {
                    formats.as_array().and_then(|items| {
                        items.iter().find(|fmt| {
                            field_str(fmt, "ext") == "vtt" && !field_str(fmt, "url").is_empty()
                        })
                    })
                });
                let mut step =
                    build_subtitle_step(task, file_index, 10 + sub_index as i32, language);
                if let Some(subtitle) = subtitle {
                    step.url = field_str(subtitle, "url").to_string();
                    let cookie = to_cookie_header(&parse_cookies(&config.user_cookie));
                    if !cookie.is_empty() {
                        step.headers.insert("cookie".to_string(), cookie);
                    }
                    let outcome = step.run(hooks.clone())?;
                    if outcome == RunOutcome::Cancelled {
                        task.status = TaskStatus::Paused;
                        return Ok(RunOutcome::Cancelled);
                    }
                } else {
                    delete_placeholder(&step.output_path());
                }
            }
            // 合并视频与首选音频。
            let video_path = video_spec
                .as_ref()
                .map(|spec| resource_path(task, file_index, "video", "", &spec.extension));
            let audio_path = audio_spec
                .as_ref()
                .map(|spec| resource_path(task, file_index, "audio", "", &spec.extension));
            let has_video = video_path
                .as_ref()
                .map(|path| path.exists())
                .unwrap_or(false);
            let has_audio = audio_path
                .as_ref()
                .map(|path| path.exists())
                .unwrap_or(false);
            let output_path = task.file_path(file_index);
            if let Some(parent) = output_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let metadata_title = if config.should_embed_metadata {
                info.as_ref()
                    .and_then(|info| info.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            } else {
                String::new()
            };
            let metadata_artist = if config.should_embed_metadata {
                info.as_ref()
                    .and_then(|info| {
                        info.get("uploader")
                            .and_then(Value::as_str)
                            .or_else(|| info.get("channel").and_then(Value::as_str))
                    })
                    .unwrap_or("")
                    .to_string()
            } else {
                String::new()
            };
            let chapters = if config.should_embed_chapters {
                info.as_ref()
                    .and_then(|info| info.get("chapters"))
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let has_range = start_time > 0 || end_time > 0;
            let has_metadata = !metadata_title.is_empty()
                || chapters
                    .as_array()
                    .map(|items| !items.is_empty())
                    .unwrap_or(false)
                || has_range;
            if has_video && has_audio {
                let video_path = video_path.clone().unwrap();
                let audio_path = audio_path.clone().unwrap();
                if has_metadata {
                    let outcome = run_ffmpeg_with_metadata(
                        &ffmpeg.path(),
                        &ffmpeg.ffprobe_path(),
                        &[video_path, audio_path],
                        &output_path,
                        (start_time, end_time),
                        &metadata_title,
                        &metadata_artist,
                        &chapters,
                        &part_dir,
                        &hooks,
                    )?;
                    if outcome == RunOutcome::Cancelled {
                        task.status = TaskStatus::Paused;
                        return Ok(RunOutcome::Cancelled);
                    }
                } else {
                    let mut merge = FFmpegStep::new(0);
                    merge.base.output_path = output_path.to_string_lossy().into_owned();
                    merge.video_extension = video_spec
                        .as_ref()
                        .map(|s| s.extension.clone())
                        .unwrap_or_default();
                    merge.audio_extension = audio_spec
                        .as_ref()
                        .map(|s| s.extension.clone())
                        .unwrap_or_default();
                    merge.resource_video_path = video_path.clone();
                    merge.resource_audio_path = Some(audio_path.clone());
                    let fake_video = FFmpegResourceStep {
                        http: build_step(0, "", &task.http, None),
                        role: "video".to_string(),
                        extension: String::new(),
                        raw_file_size: 0,
                        seg_start_time: 0.0,
                        probe_end_byte: 0,
                        start_time: 0.0,
                        end_time: 0.0,
                        header_data: Vec::new(),
                        container_index: None,
                        patched_header: Vec::new(),
                    };
                    let fake_audio = FFmpegResourceStep {
                        http: build_step(1, "", &task.http, None),
                        role: "audio".to_string(),
                        extension: String::new(),
                        raw_file_size: 0,
                        seg_start_time: 0.0,
                        probe_end_byte: 0,
                        start_time: 0.0,
                        end_time: 0.0,
                        header_data: Vec::new(),
                        container_index: None,
                        patched_header: Vec::new(),
                    };
                    let outcome = merge.run(&[&fake_video, &fake_audio], &hooks, ffmpeg)?;
                    if outcome == RunOutcome::Cancelled {
                        task.status = TaskStatus::Paused;
                        return Ok(RunOutcome::Cancelled);
                    }
                }
            } else if let Some(single) = video_path.clone().or(audio_path.clone()) {
                if single.exists() {
                    let same_container = single
                        .extension()
                        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
                        == output_path
                            .extension()
                            .map(|ext| ext.to_string_lossy().to_ascii_lowercase());
                    if same_container && !has_metadata {
                        if let Err(error) = std::fs::rename(&single, &output_path) {
                            return Err(TaskError::new("写入文件失败：{detail}")
                                .with_param("detail", error));
                        }
                    } else {
                        let outcome = run_ffmpeg_with_metadata(
                            &ffmpeg.path(),
                            &ffmpeg.ffprobe_path(),
                            &[single],
                            &output_path,
                            (start_time, end_time),
                            &metadata_title,
                            &metadata_artist,
                            &chapters,
                            &part_dir,
                            &hooks,
                        )?;
                        if outcome == RunOutcome::Cancelled {
                            task.status = TaskStatus::Paused;
                            return Ok(RunOutcome::Cancelled);
                        }
                    }
                }
            } else {
                delete_placeholder(&output_path);
            }
            done_steps += 1;
            update_progress(
                task,
                &hooks,
                total_steps,
                done_steps,
                100.0,
                total_received,
                0,
            );
        }
    }
    // 封面步骤。
    if task.is_cover_enabled && !task.cover_url.is_empty() {
        let mut cover = build_cover_step(task, 100);
        cover.url = task.cover_url.clone();
        let outcome = cover.run(hooks.clone())?;
        if outcome == RunOutcome::Cancelled {
            task.status = TaskStatus::Paused;
            return Ok(RunOutcome::Cancelled);
        }
    }
    let _ = delete_path(&part_dir);
    task.status = TaskStatus::Completed;
    task.progress = 100.0;
    task.speed = 0;
    if task.file_size == 0 {
        task.file_size = total_received;
    }
    (hooks.progress)(task.file_size, 0, 100.0);
    Ok(RunOutcome::Completed)
}

/// 生产入口：使用 `YtDlpRuntime::probe_formats` 提取视频信息。
pub fn run_youtube_task(
    task: &mut YouTubeTask,
    runtime: &YtDlpRuntime,
    ffmpeg: &FFmpegRuntime,
    config: &YtDlpConfig,
    hooks: RunHooks,
) -> Result<RunOutcome, TaskError> {
    let runtime_for_extract = runtime.clone();
    let config_for_extract = config.clone();
    run_youtube_task_with_extractor(task, runtime, ffmpeg, config, hooks, move |url| {
        runtime_for_extract.probe_formats(url, &config_for_extract)
    })
}

/// 供 `parser_chain` 测试/调用：返回当前配置与默认运行时。
pub fn default_yt_dlp_runtime() -> YtDlpRuntime {
    YtDlpRuntime::default()
}

/// 构造 YouTube 草稿面板所需的格式/字幕/音轨选项（对应上游 `YoutubeDraftCard` 的
/// `buildVideoTiers`/`buildAudioTiers`/`buildSubtitleChoices`/`buildAudioLanguageChoices`）。
pub fn build_inspection(info: &Value, config: &YtDlpConfig) -> Value {
    let mut task_options = YtDlpTaskOptions::default();
    task_options.max_video_height = config.default_quality;
    task_options.video_codec = config.video_codec.clone();
    task_options.max_audio_bitrate = config.default_audio_quality;
    let video_tiers: Vec<Value> = super::yt_dlp::build_video_tiers(info, &task_options)
        .into_iter()
        .map(|(value, label)| json!({"value": value, "label": label}))
        .collect();
    let audio_tiers: Vec<Value> = super::yt_dlp::build_audio_tiers(info, &task_options)
        .into_iter()
        .map(|(value, label)| json!({"value": value, "label": label}))
        .collect();
    let (subtitle_choices, automatic) = super::yt_dlp::build_subtitle_choices(info, "自动生成");
    let subtitle: Vec<Value> = subtitle_choices
        .into_iter()
        .map(|(value, label)| {
            json!({
                "value": value,
                "label": label,
                "automatic": automatic.contains(&value),
            })
        })
        .collect();
    let audio_languages: Vec<Value> = super::yt_dlp::build_audio_language_choices(info)
        .into_iter()
        .map(|(value, label)| json!({"value": value, "label": label}))
        .collect();
    let uploader = {
        let uploader = field_str(info, "uploader");
        if uploader.is_empty() {
            field_str(info, "channel")
        } else {
            uploader
        }
    };
    json!({
        "title": field_str(info, "title"),
        "uploader": uploader,
        "duration": field_int(info, "duration"),
        "thumbnail": field_str(info, "thumbnail"),
        "video_tiers": video_tiers,
        "audio_tiers": audio_tiers,
        "subtitle_choices": subtitle,
        "audio_language_choices": audio_languages,
        "is_playlist": info.get("_type").and_then(Value::as_str) == Some("playlist"),
        "default_quality": config.default_quality,
        "video_codec": config.video_codec,
        "default_audio_quality": config.default_audio_quality,
    })
}

/// 对应 `YouTubeTask.setOptions`：应用保存的画质/轨道/字幕/封面/裁剪选项。
pub fn apply_youtube_options_json(task: &mut YouTubeTask, options: &Value) {
    if let Some(value) = options.get("maxVideoHeight").and_then(Value::as_i64) {
        task.options.max_video_height = value;
    }
    if let Some(value) = options.get("videoCodec").and_then(Value::as_str) {
        task.options.video_codec = value.to_string();
    }
    if let Some(value) = options.get("videoFormatId").and_then(Value::as_str) {
        task.options.video_format_id = value.to_string();
    }
    if let Some(value) = options.get("maxAudioBitrate").and_then(Value::as_i64) {
        task.options.max_audio_bitrate = value;
    }
    if let Some(value) = options.get("audioFormatId").and_then(Value::as_str) {
        task.options.audio_format_id = value.to_string();
    }
    if let Some(value) = options.get("isVideoEnabled").and_then(Value::as_bool) {
        task.options.is_video_enabled = value;
    }
    if let Some(value) = options.get("isAudioEnabled").and_then(Value::as_bool) {
        task.options.is_audio_enabled = value;
    }
    if let Some(value) = options.get("audioLanguages").and_then(Value::as_str) {
        task.options.audio_languages = value.to_string();
    }
    if let Some(value) = options.get("subtitleLanguages").and_then(Value::as_str) {
        task.subtitle_languages = value.to_string();
    }
    if let Some(value) = options
        .get("shouldIncludeAutoSubs")
        .and_then(Value::as_bool)
    {
        task.should_include_auto_subs = value;
    }
    if let Some(value) = options.get("coverUrl").and_then(Value::as_str) {
        task.cover_url = value.to_string();
    }
    if let Some(value) = options.get("isCoverEnabled").and_then(Value::as_bool) {
        task.is_cover_enabled = value;
    }
    if let Some(value) = options.get("startTime").and_then(Value::as_i64) {
        task.start_time = value;
    }
    if let Some(value) = options.get("endTime").and_then(Value::as_i64) {
        task.end_time = value;
    }
    task.update_steps();
}

/// 构造上游任务选项 JSON（供 FFI/Flutter 草稿回放）。
pub fn youtube_options_json(task: &YouTubeTask) -> Value {
    json!({
        "maxVideoHeight": task.options.max_video_height,
        "videoCodec": task.options.video_codec,
        "videoFormatId": task.options.video_format_id,
        "maxAudioBitrate": task.options.max_audio_bitrate,
        "audioFormatId": task.options.audio_format_id,
        "isVideoEnabled": task.options.is_video_enabled,
        "isAudioEnabled": task.options.is_audio_enabled,
        "audioLanguages": task.options.audio_languages,
        "subtitleLanguages": task.subtitle_languages,
        "shouldIncludeAutoSubs": task.should_include_auto_subs,
        "coverUrl": task.cover_url,
        "isCoverEnabled": task.is_cover_enabled,
        "isPlaylist": task.is_playlist,
        "startTime": task.start_time,
        "endTime": task.end_time,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_info() -> Value {
        json!({
            "title": "Demo Video",
            "uploader": "Tester",
            "formats": [
                {"format_id":"137","protocol":"https","url":"https://cdn.example/v.mp4","ext":"mp4","height":1080,"fps":30,"vcodec":"avc1","acodec":"none","filesize":1000},
                {"format_id":"140","protocol":"https","url":"https://cdn.example/a.m4a","ext":"m4a","vcodec":"none","acodec":"mp4a","abr":128,"filesize":200}
            ],
            "subtitles": {"en": [{"ext":"vtt","url":"https://cdn.example/en.vtt"}]}
        })
    }

    #[test]
    fn parser_matches_youtube_hosts_only() {
        let parser = YtDlpParser::new(YtDlpRuntime::default());
        assert!(parser.match_options(&TaskOptions::new("https://www.youtube.com/watch?v=abc")));
        assert!(parser.match_options(&TaskOptions::new("https://youtu.be/abc")));
        assert!(parser.match_options(&TaskOptions::new("https://music.youtube.com/watch?v=abc")));
        assert!(!parser.match_options(&TaskOptions::new("https://notyoutube.com/watch?v=abc")));
        assert!(!parser.match_options(&TaskOptions::new("https://example.com/a.mp4")));
    }

    #[test]
    fn parser_parse_sets_name_defaults_and_playlist_flag() {
        let dir = std::env::temp_dir().join(format!("ghost-ytdlp-parse-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let title_file = dir.join("oembed.json");
        std::fs::write(&title_file, r#"{"title":"测试 视频 / 1"}"#).unwrap();
        // 用一个本地 tiny_http 模拟 oembed（路径任意）。
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let th = std::thread::spawn(move || {
            for req in server.incoming_requests().take(1) {
                let _ = req.respond(
                    tiny_http::Response::from_string(r#"{"title":"测试 视频 / 1"}"#).with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"application/json"[..],
                        )
                        .unwrap(),
                    ),
                );
            }
        });
        let parser = YtDlpParser::new(YtDlpRuntime::default()).with_oembed_url(addr);
        let mut options = TaskOptions::new("https://www.youtube.com/watch?v=abc&list=PL1");
        options.output_folder = dir.clone();
        options.headers.insert(
            "Cookie".to_string(),
            "LOGIN_INFO=xyz; SAPISID=abc".to_string(),
        );
        let task = parser.parse(&options).unwrap();
        th.join().unwrap();
        assert!(task.is_playlist);
        assert!(task.name.ends_with(".mp4"));
        assert!(task.name.contains("测试 视频"), "name={}", task.name);
        assert_eq!(task.options.max_video_height, 0);
        assert_eq!(task.options.video_codec, "auto");
        assert!(task.options.is_video_enabled && task.options.is_audio_enabled);
        assert_eq!(
            current_yt_dlp_config().user_cookie,
            "LOGIN_INFO=xyz; SAPISID=abc"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_defaults_validation_and_auth_cookie_extraction() {
        let config = YtDlpConfig::default();
        assert_eq!(config.default_quality, 0);
        assert_eq!(config.video_codec, "auto");
        assert_eq!(config.default_audio_quality, 0);
        assert!(config.should_embed_metadata && config.should_embed_chapters);
        assert_eq!(config.subtitle_languages, "en");
        let normalized = YtDlpConfig {
            default_quality: 999,
            video_codec: "bad".into(),
            default_audio_quality: 999,
            ..YtDlpConfig::default()
        }
        .normalized();
        assert_eq!(normalized.default_quality, 0);
        assert_eq!(normalized.video_codec, "auto");
        assert_eq!(normalized.default_audio_quality, 0);
        let parsed = parse_yt_dlp_config_json(&yt_dlp_config_to_json(&config)).unwrap();
        assert_eq!(parsed.default_quality, 0);

        assert_eq!(
            extract_auth_cookie("a=1; LOGIN_INFO=2; SAPISID=3 ; b=4").as_deref(),
            Some("a=1; LOGIN_INFO=2; SAPISID=3; b=4")
        );
        assert_eq!(
            extract_auth_cookie("a=1;\nLOGIN_INFO=2; SAPISID=3").as_deref(),
            Some("a=1; LOGIN_INFO=2; SAPISID=3")
        );
        assert!(extract_auth_cookie("a=1; b=2").is_none());
        assert!(extract_auth_cookie("LOGIN_INFO=2; SAPISID=").is_none());

        // Netcape 文件：仅接受 YouTube 域（含子域标记）、未过期、路径为 / 的行。
        let netscape = "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tLOGIN_INFO\tabc\n.other.com\tTRUE\t/\tTRUE\t0\tSAPISID\tbad\n.www.youtube.com\tFALSE\t/\tTRUE\t0\tSAPISID\txyz\n";
        let parsed = parse_cookies(netscape);
        assert!(has_auth_cookies(&parsed));
        assert_eq!(
            to_cookie_header(&parsed),
            "LOGIN_INFO=abc; SAPISID=xyz"
        );
    }

    #[test]
    fn set_tracks_videos_and_side_paths_match_upstream() {
        let mut task =
            YouTubeTask::new("Demo.mp4", "https://youtu.be/x", PathBuf::from("/tmp/out"));
        task.set_tracks(true, true, false);
        task.set_videos(&[
            json!({"id":"a","title":"one","duration":10}),
            json!({"id":"b","title":"one","duration":20}),
            json!({"id":"c","title":"two","duration":30}),
        ]);
        assert!(task.is_output_folder());
        assert_eq!(task.name, "Demo");
        assert_eq!(task.files.len(), 3);
        assert_eq!(task.files[0].relative_path, "one.mp4");
        assert_eq!(task.files[1].relative_path, "one(1).mp4");
        assert_eq!(task.files[2].relative_path, "two.mp4");
        assert_eq!(task.file_path(0), PathBuf::from("/tmp/out/Demo/one.mp4"));
        assert_eq!(
            task.side_path(0, "en.vtt"),
            PathBuf::from("/tmp/out/Demo/one.en.vtt")
        );
        assert_eq!(task.part_dir(), PathBuf::from("/tmp/out/.Demo.ytdlp-parts"));
        task.set_tracks(false, true, false);
        assert_eq!(task.files[0].relative_path, "one.m4a");
        task.set_subtitle_languages("en, zh-Hans", true);
        assert_eq!(
            parse_languages(&task.subtitle_languages),
            vec!["en", "zh-Hans"]
        );
        let json = youtube_options_json(&task);
        assert_eq!(json["isVideoEnabled"], false);
        assert_eq!(json["isAudioEnabled"], true);
    }

    #[cfg(unix)]
    #[test]
    fn runtime_probe_formats_uses_executable_json_and_retries_without_cookies() {
        let dir = std::env::temp_dir().join(format!("ghost-ytdlp-runtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("yt-dlp");
        // 第一次带 --cookies 时输出 requested format is not available；不带时输出 JSON。
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$*\" in *--cookies*) echo 'ERROR: requested format is not available' >&2; exit 1;; esac\nprintf '%s\\n' '{\"formats\":[{\"format_id\":\"18\",\"protocol\":\"https\",\"url\":\"https://x/v.mp4\",\"ext\":\"mp4\",\"vcodec\":\"avc1\",\"acodec\":\"mp4a\"}]}'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        let runtime = YtDlpRuntime::new(&dir).with_executable(script.to_string_lossy().to_string());
        assert_eq!(runtime.path(), script.to_string_lossy());
        let config = YtDlpConfig {
            user_cookie: "LOGIN_INFO=abc".into(),
            ..YtDlpConfig::default()
        };
        let info = runtime
            .probe_formats("https://youtu.be/x", &config)
            .unwrap();
        assert_eq!(info["formats"][0]["format_id"], "18");
        let empty = YtDlpRuntime::new(&dir).with_executable("");
        assert!(empty.probe_formats("https://youtu.be/x", &config).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_task_downloads_video_audio_and_merges_with_fake_ffmpeg() {
        use tiny_http::{Header, Response, Server};
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let th = std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(50)) {
                    let url = req.url().to_string();
                    let body: Vec<u8> = if url.contains("/v.mp4") {
                        (0..512u32).map(|i| (i % 251) as u8).collect()
                    } else if url.contains("/a.m4a") {
                        (0..256u32).map(|i| (i % 239) as u8).collect()
                    } else {
                        b"WEBVTT\n".to_vec()
                    };
                    let _ = req.respond(
                        Response::from_data(body).with_header(
                            Header::from_bytes(
                                &b"Content-Type"[..],
                                &b"application/octet-stream"[..],
                            )
                            .unwrap(),
                        ),
                    );
                }
            }
        });
        let dir = std::env::temp_dir().join(format!("ghost-ytdlp-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ffmpeg = bin.join("ffmpeg");
        let ffprobe = bin.join("ffprobe");
        std::fs::write(
            &ffmpeg,
            "#!/bin/sh\nfor last; do :; done\nprintf 'MERGED' > \"$last\"\nexit 0\n",
        )
        .unwrap();
        std::fs::write(&ffprobe, "#!/bin/sh\necho 10\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [&ffmpeg, &ffprobe] {
                let mut perms = std::fs::metadata(path).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(path, perms).unwrap();
            }
        }
        let mut task = YouTubeTask::new("Demo.mp4", "https://youtu.be/x", dir.join("out"));
        task.http.output_folder = task.output_folder.clone();
        task.options.is_video_enabled = true;
        task.options.is_audio_enabled = true;
        task.subtitle_languages = "en".into();
        task.http.headers.insert("User-Agent".into(), "test".into());
        let runtime = YtDlpRuntime::default();
        let ff = FFmpegRuntime::new(&bin).with_overrides(
            ffmpeg.to_string_lossy().to_string(),
            ffprobe.to_string_lossy().to_string(),
        );
        let config = YtDlpConfig {
            should_embed_metadata: false,
            should_embed_chapters: false,
            ..YtDlpConfig::default()
        };
        let info = sample_info();
        let info_for_result = info.clone();
        let info_for_extract = info.clone();
        let outcome = run_youtube_task_with_extractor(
            &mut task,
            &runtime,
            &ff,
            &config,
            RunHooks::default(),
            move |_url| {
                let mut value = info_for_extract.clone();
                let addr_for_thread = addr.clone();
                if let Some(formats) = value.get_mut("formats").and_then(Value::as_array_mut) {
                    for fmt in formats {
                        let path = if fmt["ext"] == "mp4" {
                            "/v.mp4"
                        } else {
                            "/a.m4a"
                        };
                        fmt["url"] = json!(format!("{addr_for_thread}{path}"));
                    }
                }
                if let Some(subs) = value.get_mut("subtitles").and_then(Value::as_object_mut) {
                    for (_, formats) in subs.iter_mut() {
                        if let Some(items) = formats.as_array_mut() {
                            for item in items {
                                item["url"] = json!(format!("{addr_for_thread}/sub.vtt"));
                            }
                        }
                    }
                }
                Ok(value)
            },
        )
        .unwrap();
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(outcome, RunOutcome::Completed);
        assert_eq!(task.status, TaskStatus::Completed);
        assert_eq!(std::fs::read(dir.join("out/Demo.mp4")).unwrap(), b"MERGED");
        assert_eq!(
            std::fs::read(dir.join("out/Demo.en.vtt")).unwrap(),
            b"WEBVTT\n"
        );
        let _ = info_for_result;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
