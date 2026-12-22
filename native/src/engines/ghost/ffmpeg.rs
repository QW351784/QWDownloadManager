//! 逐行移植自 Ghost Downloader 3 `features/ffmpeg_pack/{task,pack,config}.py`
//! （GPL-3.0，按 AGPL-3.0-or-later 兼容方式移植，保留上游版权）。
//!
//! 覆盖：Range 探测与容器索引探测、`FFmpegResourceStep`（裁剪区间下载与
//! patchedHeader 拼接）、`FFmpegStep`（ffmpeg 音视频合并/裁剪与进度解析）、
//! `FFmpegTask`（时长/裁剪/改名/文件大小/relink/状态机）、`VideoParser`、
//! `MergeParser` 以及 FFmpeg 运行时路径解析。
//! 差异：Python asyncio 子进程/协程改为阻塞线程（并发读 stdout/stderr），
//! 取消通过 `RunHooks::cancelled` 轮询并终止 ffmpeg 进程；配置页与二进制一键安装属于界面/更新层。

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use url::Url;

use super::checksum;
use super::ffmpeg_container::{
    build_segment_range, build_time_suffix, find_moov_range, parse_container_index, ContainerIndex,
};
use super::filesystem::{delete_path, split_stem_ext, to_safe_filename};
use super::http::{match_range, HttpTaskStep};
use super::pack::{build_step, probe, BuiltHttpTask};
use super::runner::{RunHooks, RunOutcome};
use super::task::{
    MergeTaskOptions, RemoteFile, ResourceTaskOptions, Task, TaskError, TaskOptions, TaskStatus,
    TaskStep,
};

pub const HEAD_PROBE_SIZE: usize = 64 << 10;
pub const ISOBMFF_BOX_TYPES: &[&[u8; 4]] = &[
    b"ftyp", b"styp", b"moof", b"moov", b"free", b"skip", b"mdat", b"pdin",
];
pub const FORMAT_BY_EXT: &[(&str, &str)] = &[
    (".mp4", "mp4"),
    (".m4v", "mp4"),
    (".mov", "mov"),
    (".webm", "webm"),
    (".mkv", "matroska"),
    (".m4a", "ipod"),
];
pub const VIDEO_EXTENSIONS: &[&str] = &[".mp4", ".m4v", ".mov", ".webm"];
pub const VIDEO_CONTENT_TYPES: &[&str] =
    &["video/mp4", "video/x-m4v", "video/quicktime", "video/webm"];
pub const FFMPEG_REPO: &str = "XiaoYouChR/Ghost-Downloader-FFmpeg";
pub const FFMPEG_MIRROR_REPO: &str = "XiaoYouChR/Ghost-Downloader-FFmpeg";

fn strip_time_suffix(stem: &str) -> String {
    static TIME_SUFFIX_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"\s*\[\d{2,}m\d{2}s-\d{2,}m\d{2}s\]$").unwrap());
    TIME_SUFFIX_RE.replace(stem, "").into_owned()
}

/// 对应 `task.py::toResourcePath`。
pub fn to_resource_path(task: &Task, role: &str, extension: &str) -> PathBuf {
    if extension.is_empty() {
        task.part_path().join(role)
    } else {
        task.part_path().join(format!("{role}.{extension}"))
    }
}

/// 对应 `task.py::fetchRange`：Range GET + 206/Content-Range/长度校验。
#[allow(clippy::too_many_arguments)]
pub fn fetch_range(
    url: &str,
    offset: u64,
    length: u64,
    headers: &HashMap<String, String>,
    client_profile: &str,
    user_agent: &str,
    _source_user_agent: &str,
    require_exact_length: bool,
) -> Result<Vec<u8>, TaskError> {
    if length == 0 {
        return Err(TaskError::new("服务器返回的数据不完整"));
    }
    let end = offset
        .checked_add(length - 1)
        .ok_or_else(|| TaskError::new("服务器返回的数据不完整"))?;

    let mut template = HttpTaskStep::new(0);
    template.headers = headers.clone();
    template.client_profile = client_profile.to_string();
    template.user_agent = user_agent.to_string();
    let (filtered_headers, client_ua) = template.client_identity();

    let mut builder = crate::engines::ghost::configure_ghost_client(Client::builder())
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(30))
        .redirect(Policy::limited(10));
    if !client_ua.is_empty() {
        builder = builder.user_agent(client_ua);
    }
    let client = builder.build().map_err(|error| {
        TaskError::new("创建 HTTP 客户端失败：{detail}").with_param("detail", error)
    })?;

    let mut request = client.get(url);
    for (key, value) in &filtered_headers {
        if key.eq_ignore_ascii_case("accept-encoding")
            || key.eq_ignore_ascii_case("range")
            || key.eq_ignore_ascii_case("user-agent")
        {
            continue;
        }
        request = request.header(key.as_str(), value.as_str());
    }
    request = request
        .header("range", format!("bytes={offset}-{end}"))
        .header("accept-encoding", "identity");

    let response = request
        .send()
        .map_err(|error| TaskError::new("请求失败：{detail}").with_param("detail", error))?;
    let status = response.status().as_u16();
    let content_range = response
        .headers()
        .get("content-range")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    if status != 206 || !match_range(&content_range, offset as i64, end as i64, None) {
        return Err(
            TaskError::new("服务器拒绝了范围请求，状态码：{status}").with_param("status", status)
        );
    }
    let data = response
        .bytes()
        .map_err(|error| TaskError::new("读取响应失败：{detail}").with_param("detail", error))?
        .to_vec();
    if data.is_empty()
        || (require_exact_length && data.len() != length as usize)
        || data.len() > length as usize
    {
        return Err(TaskError::new("服务器返回的数据不完整"));
    }
    Ok(data)
}

/// 对应 `task.py::probeContainerIndex`：首探 64K，最多 3 轮补齐 moov/cues/sidx。
#[allow(clippy::too_many_arguments)]
pub fn probe_container_index(
    url: &str,
    file_size: u64,
    probe_size: usize,
    headers: &HashMap<String, String>,
    client_profile: &str,
    user_agent: &str,
    source_user_agent: &str,
) -> Result<Option<(Vec<u8>, ContainerIndex)>, TaskError> {
    let has_known_size = file_size > 0;
    let first_len = if has_known_size {
        file_size.min(probe_size as u64) as usize
    } else {
        probe_size
    };
    if first_len == 0 {
        return Ok(None);
    }
    let mut header_data = fetch_range(
        url,
        0,
        first_len as u64,
        headers,
        client_profile,
        user_agent,
        source_user_agent,
        has_known_size,
    )?;
    for _ in 0..3 {
        let size_i64 = file_size.min(i64::MAX as u64) as i64;
        let Some((prefix, offset, length)) = find_moov_range(&header_data, size_i64) else {
            break;
        };
        if length == 0 {
            break;
        }
        let extra = fetch_range(
            url,
            offset,
            length,
            headers,
            client_profile,
            user_agent,
            source_user_agent,
            has_known_size,
        )?;
        header_data = prefix;
        header_data.extend_from_slice(&extra);
    }
    let Some(index) = parse_container_index(&header_data) else {
        return Ok(None);
    };
    if index.duration <= 0.0 {
        return Ok(None);
    }
    Ok(Some((header_data, index)))
}

// ---------------------------------------------------------------------------
// FFmpeg 运行时（对应 config.py）
// ---------------------------------------------------------------------------

/// 对应 `config.py::FFmpegConfig`。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FFmpegConfig {
    pub install_folder: PathBuf,
}

impl Default for FFmpegConfig {
    fn default() -> Self {
        Self {
            install_folder: default_ffmpeg_install_folder(),
        }
    }
}

impl FFmpegConfig {
    pub fn normalized(&self) -> Self {
        let folder = if self.install_folder.as_os_str().is_empty() {
            default_ffmpeg_install_folder()
        } else if self.install_folder.is_relative() {
            data_root().join(&self.install_folder)
        } else {
            self.install_folder.clone()
        };
        Self {
            install_folder: folder,
        }
    }
}

fn data_root() -> PathBuf {
    dirs::data_local_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("GhostDownloader")
}

fn default_ffmpeg_install_folder() -> PathBuf {
    data_root().join("FFmpeg")
}

static FFMPEG_CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static FFMPEG_CURRENT_CONFIG: OnceLock<Mutex<FFmpegConfig>> = OnceLock::new();
static FFMPEG_CONFIG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn ffmpeg_config_path_slot() -> &'static Mutex<Option<PathBuf>> {
    FFMPEG_CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn ffmpeg_current_config_slot() -> &'static Mutex<FFmpegConfig> {
    FFMPEG_CURRENT_CONFIG.get_or_init(|| Mutex::new(FFmpegConfig::default()))
}

fn ffmpeg_config_lock() -> &'static Mutex<()> {
    FFMPEG_CONFIG_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn parse_ffmpeg_config_json(text: &str) -> FFmpegConfig {
    serde_json::from_str::<FFmpegConfig>(text)
        .unwrap_or_default()
        .normalized()
}

pub fn ffmpeg_config_to_json(config: &FFmpegConfig) -> String {
    serde_json::to_string_pretty(&config.normalized()).unwrap_or_else(|_| "{}".to_string())
}

fn read_ffmpeg_config_file(path: &Path) -> FFmpegConfig {
    fs::read_to_string(path)
        .map(|text| parse_ffmpeg_config_json(&text))
        .unwrap_or_default()
}

fn write_ffmpeg_config_file(path: &Path, config: &FFmpegConfig) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, ffmpeg_config_to_json(config))?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&temp, path)
}

pub fn set_ffmpeg_config_store_path(path: PathBuf) {
    let loaded = read_ffmpeg_config_file(&path);
    if let Ok(mut slot) = ffmpeg_current_config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = ffmpeg_config_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_ffmpeg_config() -> FFmpegConfig {
    ffmpeg_current_config_slot()
        .lock()
        .map(|value| value.clone().normalized())
        .unwrap_or_default()
}

pub fn update_ffmpeg_config(config: FFmpegConfig) -> Result<FFmpegConfig, String> {
    let normalized = config.normalized();
    let _guard = ffmpeg_config_lock()
        .lock()
        .map_err(|_| "FFmpeg 配置存储不可用".to_string())?;
    let path = ffmpeg_config_path_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_ffmpeg_config_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = ffmpeg_current_config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

/// 对应 `config.py::buildAssetTarget`。
pub fn build_asset_target() -> Result<&'static str, TaskError> {
    let is_arm = cfg!(target_arch = "aarch64");
    if cfg!(windows) {
        return Ok(if is_arm { "winarm64" } else { "win64" });
    }
    if cfg!(target_os = "macos") {
        return Ok(if is_arm { "macos-arm64" } else { "macos-x64" });
    }
    if cfg!(target_os = "linux") || cfg!(target_os = "android") {
        return Ok(if is_arm { "linux-arm64" } else { "linux-x64" });
    }
    Err(
        TaskError::new("当前平台暂不支持一键安装 FFmpeg: {platform}")
            .with_param("platform", std::env::consts::OS),
    )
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

pub fn ffmpeg_archive_extension() -> &'static str {
    if cfg!(target_os = "windows") {
        "zip"
    } else {
        "tar.gz"
    }
}

/// 对应 `config.py::FFmpegRuntime` 的路径解析。
#[derive(Clone, Debug)]
pub struct FFmpegRuntime {
    pub install_folder: PathBuf,
    /// 测试/设置覆盖：`Some("")` 表示明确视为未安装。
    pub ffmpeg_override: Option<String>,
    pub ffprobe_override: Option<String>,
}

impl Default for FFmpegRuntime {
    fn default() -> Self {
        Self {
            install_folder: current_ffmpeg_config().install_folder,
            ffmpeg_override: None,
            ffprobe_override: None,
        }
    }
}

impl FFmpegRuntime {
    pub fn new(install_folder: impl Into<PathBuf>) -> Self {
        Self {
            install_folder: install_folder.into(),
            ffmpeg_override: None,
            ffprobe_override: None,
        }
    }

    pub fn with_overrides(mut self, ffmpeg: impl Into<String>, ffprobe: impl Into<String>) -> Self {
        self.ffmpeg_override = Some(ffmpeg.into());
        self.ffprobe_override = Some(ffprobe.into());
        self
    }

    pub fn path(&self) -> String {
        if let Some(value) = &self.ffmpeg_override {
            return value.clone();
        }
        if cfg!(target_os = "android") {
            let binary = self.install_folder.join("libffmpeg.so");
            return if binary.exists() {
                binary.to_string_lossy().into_owned()
            } else {
                String::new()
            };
        }
        find_executable(&self.install_folder, "ffmpeg")
    }

    pub fn ffprobe_path(&self) -> String {
        if let Some(value) = &self.ffprobe_override {
            return value.clone();
        }
        if cfg!(target_os = "android") {
            let binary = self.install_folder.join("libffprobe.so");
            return if binary.exists() {
                binary.to_string_lossy().into_owned()
            } else {
                String::new()
            };
        }
        find_executable(&self.install_folder, "ffprobe")
    }

    /// 对应 `installedPaths()`。
    pub fn installed_paths(&self) -> Vec<PathBuf> {
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        vec![
            self.install_folder.join(format!("ffmpeg{suffix}")),
            self.install_folder.join(format!("ffprobe{suffix}")),
            self.install_folder.join("VERSION"),
        ]
    }

    /// 对应上游 `fetchLatestVersion()`：取 Ghost-Downloader-FFmpeg 最新 release 标签。
    pub fn fetch_latest_version(&self) -> Result<String, TaskError> {
        Ok(
            super::m3u8_config::fetch_latest_release(FFMPEG_REPO, Some(FFMPEG_MIRROR_REPO))?
                .version,
        )
    }

    /// 对应上游 `install(version, onProgress)`：下载 release 压缩包与 `.sha256`，
    /// 校验通过后解压到安装目录（校验失败删除安装包并报固定文案）。
    pub fn install(
        &self,
        version: &str,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<(), TaskError> {
        let tag = if version.trim().is_empty() {
            self.fetch_latest_version()?
        } else {
            version.trim().to_string()
        };
        self.install_release(&tag, on_progress, &mut |tag, asset, path, progress| {
            super::m3u8_config::fetch_release_asset(
                FFMPEG_REPO,
                Some(FFMPEG_MIRROR_REPO),
                tag,
                asset,
                path,
                progress,
            )
            .map(|_| ())
        })
    }

    /// 安装流程本体（下载实现可注入，测试用本地压缩包替换网络）。
    pub fn install_release(
        &self,
        tag: &str,
        on_progress: &mut dyn FnMut(f64),
        fetch: &mut dyn FnMut(&str, &str, &Path, &mut dyn FnMut(f64)) -> Result<(), TaskError>,
    ) -> Result<(), TaskError> {
        let target = build_asset_target()?;
        let asset = format!("ffmpeg-{target}.{}", ffmpeg_archive_extension());
        let sha_name = format!("{asset}.sha256");
        std::fs::create_dir_all(&self.install_folder)
            .map_err(|error| TaskError::new(error.to_string()))?;
        let archive = self.install_folder.join(&asset);
        let sha_file = self.install_folder.join(&sha_name);
        fetch(tag, &asset, &archive, on_progress)?;
        let mut ignore_progress = |_progress: f64| {};
        if let Err(error) = fetch(tag, &sha_name, &sha_file, &mut ignore_progress) {
            let _ = fs::remove_file(&archive);
            let _ = fs::remove_file(&sha_file);
            return Err(error);
        }
        let expected = fs::read_to_string(&sha_file)
            .map(|text| checksum::parse_checksum(&text))
            .unwrap_or_default();
        let _ = fs::remove_file(&sha_file);
        let actual = checksum::to_checksum(&archive, "sha256", |_| {}).unwrap_or_default();
        if expected.is_empty() || actual != expected {
            let _ = fs::remove_file(&archive);
            return Err(TaskError::new("安装包校验失败，可能已损坏，请重试"));
        }
        super::m3u8_config::install_archive(&archive, &self.install_folder)
    }

    /// 对应 `probeVersion()`：优先读 VERSION，否则 `-version` 第一行。
    pub fn probe_version(&self) -> String {
        let path = self.path();
        if path.is_empty() {
            return String::new();
        }
        if let Ok(tag) = fs::read_to_string(self.install_folder.join("VERSION")) {
            let tag = tag.trim();
            if !tag.is_empty() {
                return tag.to_string();
            }
        }
        let output = match Command::new(&path).arg("-version").output() {
            Ok(output) => output,
            Err(_) => return String::new(),
        };
        if !output.status.success() {
            return String::new();
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let line = stdout.lines().next().unwrap_or("").trim();
        let version = line
            .strip_prefix("ffmpeg version ")
            .unwrap_or(line)
            .split(" Copyright")
            .next()
            .unwrap_or("")
            .trim();
        if version.is_empty() {
            line.to_string()
        } else {
            version.to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// FFmpegResourceStep
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FFmpegResourceStep {
    pub http: HttpTaskStep,
    pub role: String,
    pub extension: String,
    pub raw_file_size: i64,
    pub seg_start_time: f64,
    pub probe_end_byte: i64,
    pub start_time: f64,
    pub end_time: f64,
    pub header_data: Vec<u8>,
    pub container_index: Option<ContainerIndex>,
    pub patched_header: Vec<u8>,
}

impl FFmpegResourceStep {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        step_index: i32,
        url: &str,
        options: &TaskOptions,
        file: Option<&RemoteFile>,
        role: &str,
        extension: &str,
        raw_file_size: i64,
        header_data: Vec<u8>,
        container_index: Option<ContainerIndex>,
    ) -> Self {
        let mut http = build_step(step_index, url, options, file);
        // 对应上游 `isinstance(self.task, HttpTask)` 检查：FFmpeg 资源步骤不属于 HttpTask，
        // 即使单分片也要发 Range 并按未知远端总长度校验 206，截取片段时不能请求整文件。
        http.is_range_step = true;
        Self {
            http,
            role: role.to_string(),
            extension: extension.to_string(),
            raw_file_size: raw_file_size.max(0),
            seg_start_time: 0.0,
            probe_end_byte: 0,
            start_time: 0.0,
            end_time: 0.0,
            header_data,
            container_index,
            patched_header: Vec::new(),
        }
    }

    pub fn output_path(&self) -> PathBuf {
        self.http.output_path()
    }

    /// 对应 `outputPath` 属性：由 `FFmpegTask::sync_base` 写入 `http.file_path`。
    pub fn set_output_path(&mut self, path: &Path) {
        let text = path.to_string_lossy().to_string();
        self.http.file_path = text.clone();
        self.http.base.output_path = text;
    }

    /// 对应 `updateSegmentRange()`。
    pub fn update_segment_range(&mut self) -> Result<(), TaskError> {
        if self.start_time <= 0.0 && self.end_time <= 0.0 {
            self.http.http_byte_offset = 0;
            self.seg_start_time = 0.0;
            self.patched_header.clear();
            if self.raw_file_size > 0 {
                self.http.file_size = self.raw_file_size;
            }
            return Ok(());
        }

        if self.header_data.is_empty() || self.container_index.is_none() {
            let probe_size = HEAD_PROBE_SIZE.max((self.probe_end_byte + 1).max(0) as usize);
            let probed = probe_container_index(
                &self.http.url,
                self.raw_file_size.max(0) as u64,
                probe_size,
                &self.http.headers,
                &self.http.client_profile,
                &self.http.user_agent,
                "",
            )?;
            if let Some((header_data, index)) = probed {
                self.header_data = header_data;
                self.container_index = Some(index);
            }
        }

        if !self.header_data.is_empty() {
            if let Some(index) = self.container_index.as_ref() {
                if let Some(seg_range) =
                    build_segment_range(&self.header_data, index, self.start_time, self.end_time)
                {
                    self.http.http_byte_offset = seg_range.seg_start as i64;
                    self.http.file_size = (seg_range.seg_end - seg_range.seg_start) as i64;
                    self.seg_start_time = seg_range.seg_start_time;
                    self.patched_header = seg_range.patched_header;
                    return Ok(());
                }
            }
        }
        Err(TaskError::new("无法解析媒体索引，无法截取片段"))
    }

    fn prepend_patched_header(&mut self) -> Result<(), TaskError> {
        if self.patched_header.is_empty() {
            return Ok(());
        }
        let path = self.output_path();
        if path.exists() {
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let tmp = path.with_file_name(format!("{file_name}.tmp"));
            let write_result = (|| -> io::Result<()> {
                let mut output = File::create(&tmp)?;
                output.write_all(&self.patched_header)?;
                let mut segment = File::open(&path)?;
                io::copy(&mut segment, &mut output)?;
                output.flush()?;
                Ok(())
            })();
            if let Err(error) = write_result {
                let _ = fs::remove_file(&tmp);
                return Err(TaskError::new("写入文件失败（{detail}）").with_param("detail", error));
            }
            if path.exists() {
                if let Err(error) = fs::remove_file(&path) {
                    let _ = fs::remove_file(&tmp);
                    return Err(
                        TaskError::new("写入文件失败（{detail}）").with_param("detail", error)
                    );
                }
            }
            if let Err(error) = fs::rename(&tmp, &path) {
                let _ = fs::remove_file(&tmp);
                return Err(TaskError::new("写入文件失败（{detail}）").with_param("detail", error));
            }
        }
        self.patched_header.clear();
        Ok(())
    }

    /// 对应 `FFmpegResourceStep.run()`。
    pub fn run(&mut self, hooks: RunHooks) -> Result<RunOutcome, TaskError> {
        if self.start_time > 0.0 || self.end_time > 0.0 {
            if self.patched_header.is_empty() {
                self.update_segment_range()?;
            }
        } else {
            self.http.http_byte_offset = 0;
            self.seg_start_time = 0.0;
            self.patched_header.clear();
            if self.raw_file_size > 0 {
                self.http.file_size = self.raw_file_size;
            }
        }
        let outcome = self.http.run(hooks)?;
        if outcome == RunOutcome::Completed {
            self.prepend_patched_header()?;
        }
        Ok(outcome)
    }
}

// ---------------------------------------------------------------------------
// FFmpegStep
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FFmpegStep {
    pub base: TaskStep,
    pub video_extension: String,
    pub audio_extension: String,
    pub should_delete_source: bool,
    pub start_time: f64,
    pub end_time: f64,
    /// 由 FFmpegTask::sync_base 维护，等价于上游 `_videoPath`/`_audioPath`。
    pub resource_video_path: PathBuf,
    pub resource_audio_path: Option<PathBuf>,
}

impl FFmpegStep {
    pub fn new(step_index: i32) -> Self {
        let mut base = TaskStep::new(step_index);
        base.can_pause = false;
        Self {
            base,
            video_extension: String::new(),
            audio_extension: String::new(),
            should_delete_source: true,
            start_time: 0.0,
            end_time: 0.0,
            resource_video_path: PathBuf::new(),
            resource_audio_path: None,
        }
    }

    pub fn output_path(&self) -> PathBuf {
        self.base.output_path()
    }

    pub fn time_range(&self) -> Option<(f64, f64)> {
        if self.start_time > 0.0 || self.end_time > 0.0 {
            Some((self.start_time, self.end_time))
        } else {
            None
        }
    }

    fn step_for_source<'a>(
        &self,
        resource_steps: &'a [&FFmpegResourceStep],
        source: Option<&Path>,
    ) -> Option<&'a FFmpegResourceStep> {
        if let Some(source) = source {
            if let Some(step) = resource_steps
                .iter()
                .copied()
                .find(|step| step.output_path() == source)
            {
                return Some(step);
            }
        }
        resource_steps
            .iter()
            .copied()
            .find(|step| step.http.base.file_index == self.base.file_index)
    }

    /// 对应 `_buildTrimArgs`：返回（每源前的 `-ss`，全局输出 `-t`）。
    fn build_trim_args(
        &self,
        resource_steps: &[&FFmpegResourceStep],
        source: Option<&Path>,
    ) -> (Vec<String>, Vec<String>) {
        let Some((start, end)) = self.time_range() else {
            return (Vec::new(), Vec::new());
        };
        let step = self.step_for_source(resource_steps, source);
        let seg_start_time = step.map(|step| step.seg_start_time).unwrap_or(0.0);
        let relative_ss = (start - seg_start_time).max(0.0);
        let duration = end - start;
        let post_args = if duration > 0.0 {
            vec!["-t".to_string(), format_float(duration)]
        } else {
            Vec::new()
        };
        (
            vec!["-ss".to_string(), format_float(relative_ss)],
            post_args,
        )
    }

    /// 对应上游 `FFmpegStep.run()`；供 FFmpegTask 与 BilibiliMergeStep 等复用。
    pub fn run(
        &mut self,
        resource_steps: &[&FFmpegResourceStep],
        hooks: &RunHooks,
        runtime: &FFmpegRuntime,
    ) -> Result<RunOutcome, TaskError> {
        let mut sources: Vec<PathBuf> = Vec::new();
        if self.resource_video_path.exists() {
            sources.push(self.resource_video_path.clone());
        }
        if let Some(audio_path) = &self.resource_audio_path {
            if audio_path.exists() {
                sources.push(audio_path.clone());
            }
        }
        if sources.is_empty() {
            return Ok(RunOutcome::Completed);
        }
        let mut output_args: Vec<String> = Vec::new();
        if self.time_range().is_some() {
            let (_, post_args) = self.build_trim_args(resource_steps, Some(&sources[0]));
            let extension = self
                .output_path()
                .extension()
                .map(|value| format!(".{}", value.to_string_lossy().to_ascii_lowercase()))
                .unwrap_or_default();
            let format = FORMAT_BY_EXT
                .iter()
                .find(|(key, _)| *key == extension)
                .map(|(_, value)| *value)
                .unwrap_or("mp4");
            output_args = post_args;
            output_args.push("-f".to_string());
            output_args.push(format.to_string());
        }
        self.run_merge(resource_steps, &sources, &output_args, hooks, runtime)
    }

    fn run_merge(
        &mut self,
        resource_steps: &[&FFmpegResourceStep],
        sources: &[PathBuf],
        output_args: &[String],
        hooks: &RunHooks,
        runtime: &FFmpegRuntime,
    ) -> Result<RunOutcome, TaskError> {
        let ffmpeg_path = runtime.path();
        let ffprobe_path = runtime.ffprobe_path();
        if ffmpeg_path.is_empty() || ffprobe_path.is_empty() {
            return Err(
                TaskError::new("{name} 未安装，请在设置中安装").with_param("name", "FFmpeg")
            );
        }

        let time_range = self.time_range();
        let total_duration = if let Some((start, end)) = time_range {
            if end > start {
                end - start
            } else {
                probe_duration(&ffprobe_path, &sources[0])
            }
        } else {
            probe_duration(&ffprobe_path, &sources[0])
        };

        let mut args: Vec<String> = vec![
            "-y".to_string(),
            "-v".to_string(),
            "error".to_string(),
            "-nostats".to_string(),
            "-progress".to_string(),
            "pipe:1".to_string(),
        ];
        for source in sources {
            let per_source_args = if time_range.is_some() {
                self.build_trim_args(resource_steps, Some(source)).0
            } else {
                Vec::new()
            };
            args.extend(per_source_args);
            args.push("-i".to_string());
            args.push(source.to_string_lossy().into_owned());
        }
        args.extend([
            "-c".to_string(),
            "copy".to_string(),
            "-strict".to_string(),
            "unofficial".to_string(),
        ]);
        args.extend(output_args.iter().cloned());
        args.push(self.output_path().to_string_lossy().into_owned());

        let mut command = Command::new(&ffmpeg_path);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            TaskError::new("无法启动 FFmpeg：{detail}").with_param("detail", error)
        })?;

        let progress = Arc::new(Mutex::new(self.base.progress));
        let progress_reader = progress.clone();
        let stdout = child.stdout.take();
        let stdout_handle = std::thread::spawn(move || {
            let Some(stdout) = stdout else {
                return;
            };
            let mut reader = BufReader::new(stdout);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let line = String::from_utf8_lossy(&raw).trim().to_string();
                if line.is_empty() {
                    continue;
                }
                if let Some(value) = line.strip_prefix("out_time_us=") {
                    if total_duration > 0.0 {
                        if let Ok(micros) = value.parse::<f64>() {
                            let current_seconds = micros.max(0.0) / 1_000_000.0;
                            if current_seconds > 0.0 {
                                let value =
                                    (current_seconds / total_duration * 100.0).clamp(0.0, 99.5);
                                if let Ok(mut slot) = progress_reader.lock() {
                                    *slot = value;
                                }
                            }
                        }
                    }
                } else if line == "progress=end" {
                    if let Ok(mut slot) = progress_reader.lock() {
                        *slot = 100.0;
                    }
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

        let mut exit_code: i32 = -1;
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
                    return Err(TaskError::new("FFmpeg 合并失败（{code}）：{detail}")
                        .with_param("code", exit_code)
                        .with_param("detail", error));
                }
            }
        }
        let _ = stdout_handle.join();
        let stderr_text = stderr_handle.join().unwrap_or_default();
        if let Ok(value) = progress.lock() {
            self.base.progress = *value;
        }

        if cancelled {
            self.base.set_status(TaskStatus::Paused);
            return Ok(RunOutcome::Cancelled);
        }

        if exit_code != 0 {
            let stderr = stderr_text.trim().to_string();
            for source in sources {
                if source.exists() {
                    let mut header = [0u8; 8];
                    let mut file = match File::open(source) {
                        Ok(file) => file,
                        Err(_) => continue,
                    };
                    let read = file.read(&mut header).unwrap_or(0);
                    let is_ebml = read >= 8 && header[..4] == [0x1A, 0x45, 0xDF, 0xA3];
                    let is_isobmff = read >= 8
                        && ISOBMFF_BOX_TYPES
                            .iter()
                            .any(|box_type| *box_type == &header[4..8]);
                    if !(is_ebml || is_isobmff) {
                        let name = source
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        return Err(TaskError::new(
                            "文件不是有效的媒体格式，可能受 DRM 保护或下载不完整：{name}",
                        )
                        .with_param("name", name));
                    }
                }
            }
            let lower = stderr.to_ascii_lowercase();
            if exit_code == -13
                || exit_code as u32 == 4_294_967_283
                || lower.contains("permission denied")
            {
                if cfg!(windows) {
                    return Err(TaskError::new(
                        "无权限写入成品文件，请更换下载目录或以管理员身份运行后重试",
                    ));
                }
                return Err(TaskError::new(
                    "无权限写入成品文件，请检查目录权限或更换下载目录",
                ));
            }
            let detail = if stderr.is_empty() {
                "unknown error".to_string()
            } else {
                stderr
            };
            return Err(TaskError::new("FFmpeg 合并失败（{code}）：{detail}")
                .with_param("code", exit_code)
                .with_param("detail", detail));
        }

        if self.should_delete_source {
            for source in sources {
                delete_path(source);
            }
        }
        Ok(RunOutcome::Completed)
    }
}

fn probe_duration(ffprobe_path: &str, video_path: &Path) -> f64 {
    let output = match Command::new(ffprobe_path)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(video_path)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(_) => return 0.0,
    };
    if !output.status.success() {
        return 0.0;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim().parse::<f64>().unwrap_or(0.0).max(0.0)
}

fn format_float(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{:.1}", value)
    } else {
        format!("{}", value)
    }
}

// ---------------------------------------------------------------------------
// FFmpegTask
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FFmpegTask {
    pub task: Task,
    pub duration: i64,
    pub start_time: i64,
    pub end_time: i64,
    pub base_name: String,
    pub raw_file_size: u64,
    pub video_data: Vec<u8>,
    pub video_index: Option<ContainerIndex>,
    pub audio_data: Vec<u8>,
    pub audio_index: Option<ContainerIndex>,
    pub video_step: FFmpegResourceStep,
    pub audio_step: Option<FFmpegResourceStep>,
    pub ffmpeg_step: FFmpegStep,
}

impl FFmpegTask {
    #[allow(clippy::too_many_arguments)]
    pub fn from_parsed(
        name: impl Into<String>,
        url: impl Into<String>,
        output_folder: PathBuf,
        file_size: u64,
        raw_file_size: u64,
        duration: i64,
        video_data: Vec<u8>,
        video_index: Option<ContainerIndex>,
        audio_data: Vec<u8>,
        audio_index: Option<ContainerIndex>,
        video_step: FFmpegResourceStep,
        audio_step: Option<FFmpegResourceStep>,
        ffmpeg_step: FFmpegStep,
    ) -> Self {
        let mut task = Task::new(name, url, "ffmpeg");
        task.output_folder = output_folder;
        task.file_size = file_size;
        let mut value = Self {
            task,
            duration,
            start_time: 0,
            end_time: 0,
            base_name: String::new(),
            raw_file_size,
            video_data,
            video_index,
            audio_data,
            audio_index,
            video_step,
            audio_step,
            ffmpeg_step,
        };
        // __post_init__
        if value.base_name.is_empty() {
            let current_name = value.task.name.clone();
            let (stem, ext) = split_stem_ext(&current_name);
            let clean_stem = strip_time_suffix(&stem);
            value.base_name = to_safe_filename(&format!("{clean_stem}{ext}"), &current_name, 200);
        }
        if value.raw_file_size == 0 && value.task.file_size > 0 && !value.is_trimmed() {
            value.raw_file_size = value.task.file_size;
        }
        value.sync_steps();
        value.update_status();
        value
    }

    pub fn name(&self) -> &str {
        &self.task.name
    }

    pub fn file_size(&self) -> u64 {
        self.task.file_size
    }

    pub fn url(&self) -> &str {
        &self.task.url
    }

    pub fn status(&self) -> TaskStatus {
        self.task.status
    }

    pub fn has_audio(&self) -> bool {
        self.audio_step.is_some()
    }

    pub fn can_trim(&self) -> bool {
        self.duration > 0
    }

    pub fn is_trimmed(&self) -> bool {
        self.start_time > 0 || self.end_time > 0
    }

    pub fn video_step(&self) -> &FFmpegResourceStep {
        &self.video_step
    }

    pub fn audio_step(&self) -> Option<&FFmpegResourceStep> {
        self.audio_step.as_ref()
    }

    pub fn ffmpeg_step(&self) -> &FFmpegStep {
        &self.ffmpeg_step
    }

    fn ffmpeg_step_selected(&self) -> bool {
        self.has_audio() || self.is_trimmed()
    }

    fn sync_base(&mut self) {
        let task_output = self.task.output_path();
        let task_output_text = task_output.to_string_lossy().to_string();
        let direct_video = !self.has_audio() && !self.is_trimmed();

        let video_path = if direct_video {
            task_output.clone()
        } else {
            to_resource_path(&self.task, "video", &self.video_step.extension)
        };
        self.video_step.http.task_output_path = task_output.clone();
        self.video_step.set_output_path(&video_path);
        self.video_step.http.base.can_pause = self.video_step.http.can_pause();

        let resource_video_path = to_resource_path(&self.task, "video", &self.video_step.extension);
        let mut resource_audio_path: Option<PathBuf> = None;
        if let Some(audio_step) = self.audio_step.as_mut() {
            let audio_path = to_resource_path(&self.task, "audio", &audio_step.extension);
            audio_step.http.task_output_path = task_output.clone();
            audio_step.set_output_path(&audio_path);
            audio_step.http.base.can_pause = audio_step.http.can_pause();
            resource_audio_path = Some(audio_path);
        }

        self.ffmpeg_step.base.can_pause = false;
        self.ffmpeg_step.base.output_path = if self.ffmpeg_step_selected() {
            task_output_text
        } else {
            String::new()
        };
        self.ffmpeg_step.resource_video_path = resource_video_path;
        self.ffmpeg_step.resource_audio_path = resource_audio_path;

        let mut steps = vec![self.video_step.http.base.clone()];
        if let Some(audio_step) = &self.audio_step {
            steps.push(audio_step.http.base.clone());
        }
        steps.push(self.ffmpeg_step.base.clone());
        self.task.steps = steps;
    }

    fn selected_statuses(&self) -> Vec<TaskStatus> {
        let mut statuses = vec![self.video_step.http.base.status];
        if let Some(audio_step) = &self.audio_step {
            statuses.push(audio_step.http.base.status);
        }
        if self.ffmpeg_step_selected() {
            statuses.push(self.ffmpeg_step.base.status);
        }
        statuses
    }

    pub fn current_snapshot(&self) -> (f64, u64, u64) {
        let mut steps: Vec<&TaskStep> = vec![&self.video_step.http.base];
        if let Some(audio_step) = &self.audio_step {
            steps.push(&audio_step.http.base);
        }
        if self.ffmpeg_step_selected() {
            steps.push(&self.ffmpeg_step.base);
        }
        if steps.is_empty() {
            return (0.0, 0, 0);
        }
        let progress: f64 = steps.iter().map(|step| step.progress).sum();
        let speed: u64 = steps.iter().map(|step| step.speed).sum();
        let received: u64 = steps.iter().map(|step| step.received_bytes).sum();
        (progress / steps.len() as f64, speed, received)
    }

    /// 覆盖基类的 `isStepSelected`：未合并且未裁剪时不选中 FFmpegStep。
    pub fn update_status(&mut self) -> TaskStatus {
        self.sync_base();
        let statuses = self.selected_statuses();
        if statuses.is_empty() {
            return self.task.status;
        }
        let next = if statuses.iter().any(|s| *s == TaskStatus::Failed) {
            TaskStatus::Failed
        } else if statuses.iter().all(|s| *s == TaskStatus::Completed) {
            if self.task.completed_at == 0 {
                self.task.completed_at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
            }
            if self.task.file_size == 0 {
                let (_, _, received) = self.current_snapshot();
                if received > 0 {
                    self.task.file_size = received;
                }
            }
            TaskStatus::Completed
        } else if statuses.iter().any(|s| *s == TaskStatus::Running) {
            TaskStatus::Running
        } else if statuses
            .iter()
            .all(|s| matches!(s, TaskStatus::Paused | TaskStatus::Completed))
        {
            TaskStatus::Paused
        } else {
            TaskStatus::Waiting
        };
        self.task.status = next;
        next
    }

    pub fn set_status(&mut self, status: TaskStatus) -> TaskStatus {
        let mut apply = |base: &mut TaskStep| {
            if base.status == TaskStatus::Completed {
                return;
            }
            if matches!(status, TaskStatus::Waiting | TaskStatus::Running)
                && base.status == TaskStatus::Failed
            {
                base.status = TaskStatus::Waiting;
                base.progress = 0.0;
                base.received_bytes = 0;
                base.speed = 0;
                base.error = None;
            }
            base.status = status;
            base.speed = 0;
            if status == TaskStatus::Completed {
                base.progress = 100.0;
                base.error = None;
            } else if matches!(status, TaskStatus::Waiting | TaskStatus::Paused) {
                base.error = None;
            }
        };
        apply(&mut self.video_step.http.base);
        if let Some(audio_step) = self.audio_step.as_mut() {
            apply(&mut audio_step.http.base);
        }
        if self.ffmpeg_step_selected() {
            apply(&mut self.ffmpeg_step.base);
        }
        self.update_status()
    }

    pub fn reset(&mut self) -> TaskStatus {
        self.task.completed_at = 0;
        self.task.should_seed = true;
        self.task.checksums.clear();
        self.video_step.http.base.reset();
        if let Some(audio_step) = self.audio_step.as_mut() {
            audio_step.http.base.reset();
        }
        self.ffmpeg_step.base.reset();
        self.update_status()
    }

    /// 对应 `setName`：保留 baseName，裁剪时重新拼接时间后缀。
    pub fn set_name(&mut self, name: &str) {
        self.task.set_name(name);
        let current_name = self.task.name.clone();
        let (stem, ext) = split_stem_ext(&current_name);
        let clean_stem = strip_time_suffix(&stem);
        self.base_name = to_safe_filename(&format!("{clean_stem}{ext}"), &current_name, 200);
        if self.is_trimmed() {
            let suffix = build_time_suffix(self.start_time as f64, self.end_time as f64);
            self.task.name =
                to_safe_filename(&format!("{clean_stem} {suffix}{ext}"), &self.base_name, 200);
        }
        self.sync_base();
        self.update_status();
    }

    /// 对应 `setTimeRange`。
    pub fn set_time_range(&mut self, start_time: i64, end_time: i64) {
        let start = start_time.max(0);
        let mut end = end_time.max(0);
        if self.duration > 0 {
            end = end.min(self.duration);
        }
        let normalize_to_full = (start == 0
            && (end == 0 || (self.duration > 0 && end >= self.duration)))
            || (end > 0 && end <= start);
        if normalize_to_full {
            self.start_time = 0;
            self.end_time = 0;
        } else {
            self.start_time = start;
            self.end_time = if end > 0 { end } else { self.duration };
        }

        let (stem, ext) = split_stem_ext(&self.base_name);
        if self.is_trimmed() {
            let suffix = build_time_suffix(self.start_time as f64, self.end_time as f64);
            self.task.name =
                to_safe_filename(&format!("{stem} {suffix}{ext}"), &self.base_name, 200);
        } else {
            self.task.name = self.base_name.clone();
        }

        self.sync_steps();
        self.update_file_size();
        self.update_status();
    }

    fn sync_steps(&mut self) {
        let trimmed = self.is_trimmed();
        let effective_end = if trimmed {
            if self.end_time != 0 {
                self.end_time
            } else {
                self.duration
            }
        } else {
            0
        };
        let effective_start = if trimmed { self.start_time } else { 0 };
        let start_f = effective_start as f64;
        let end_f = effective_end as f64;

        if !trimmed && self.video_step.raw_file_size <= 0 && self.video_step.http.file_size > 0 {
            self.video_step.raw_file_size = self.video_step.http.file_size;
        }
        self.video_step.start_time = start_f;
        self.video_step.end_time = end_f;
        if let Some(index) = self.video_index.as_ref() {
            self.video_step.header_data = self.video_data.clone();
            self.video_step.container_index = Some(index.clone());
        }
        if !trimmed && self.video_step.raw_file_size > 0 {
            self.video_step.http.http_byte_offset = 0;
            self.video_step.http.file_size = self.video_step.raw_file_size;
        }

        if let Some(audio_step) = self.audio_step.as_mut() {
            if !trimmed && audio_step.raw_file_size <= 0 && audio_step.http.file_size > 0 {
                audio_step.raw_file_size = audio_step.http.file_size;
            }
            audio_step.start_time = start_f;
            audio_step.end_time = end_f;
            if let Some(index) = self.audio_index.as_ref() {
                audio_step.header_data = self.audio_data.clone();
                audio_step.container_index = Some(index.clone());
            }
            if !trimmed && audio_step.raw_file_size > 0 {
                audio_step.http.http_byte_offset = 0;
                audio_step.http.file_size = audio_step.raw_file_size;
            }
        }
        self.ffmpeg_step.start_time = start_f;
        self.ffmpeg_step.end_time = end_f;
    }

    fn update_file_size(&mut self) {
        if !self.is_trimmed() {
            if self.raw_file_size > 0 {
                self.task.file_size = self.raw_file_size;
            }
            return;
        }
        let effective_end = if self.end_time != 0 {
            self.end_time
        } else {
            self.duration
        };
        let mut total: i64 = 0;
        let mut update = |step: &mut FFmpegResourceStep, total: &mut i64| {
            let mut step_size: i64 = 0;
            if !step.header_data.is_empty() {
                if let Some(index) = step.container_index.as_ref() {
                    if let Some(seg) = build_segment_range(
                        &step.header_data,
                        index,
                        self.start_time as f64,
                        effective_end as f64,
                    ) {
                        step_size = (seg.seg_end - seg.seg_start) as i64;
                    }
                }
            }
            if step_size <= 0
                && self.duration > 0
                && step.raw_file_size > 0
                && effective_end > self.start_time
            {
                let estimate = (step.raw_file_size as f64)
                    * ((effective_end - self.start_time) as f64)
                    / (self.duration as f64);
                step_size = (estimate as i64).max(1);
            }
            if step_size > 0 {
                step.http.file_size = step_size;
                *total += step_size;
            }
        };
        update(&mut self.video_step, &mut total);
        if let Some(audio_step) = self.audio_step.as_mut() {
            update(audio_step, &mut total);
        }
        if total > 0 {
            self.task.file_size = total as u64;
        }
    }

    pub fn set_options(&mut self, output_folder: Option<&Path>, category: Option<Option<String>>) {
        if let Some(folder) = output_folder {
            self.task.output_folder = folder.to_path_buf();
        }
        if let Some(value) = category {
            self.task.category = value;
        }
        self.sync_base();
        self.update_status();
    }

    pub fn pending_steps(&self) -> Vec<usize> {
        if self.task.status != TaskStatus::Running {
            return Vec::new();
        }
        let mut steps: Vec<(i32, usize)> = vec![(self.video_step.http.base.step_index, 0)];
        let mut next_index = 1usize;
        if let Some(audio_step) = &self.audio_step {
            steps.push((audio_step.http.base.step_index, next_index));
            next_index += 1;
        }
        if self.ffmpeg_step_selected() {
            steps.push((self.ffmpeg_step.base.step_index, next_index));
        }
        steps.sort_by_key(|(step_index, _)| *step_index);
        steps
            .into_iter()
            .filter(|(_, position)| match *position {
                0 => self.video_step.http.base.status != TaskStatus::Completed,
                _ => {
                    if let Some(audio_step) = &self.audio_step {
                        if *position == 1 {
                            return audio_step.http.base.status != TaskStatus::Completed;
                        }
                    }
                    self.ffmpeg_step.base.status != TaskStatus::Completed
                }
            })
            .map(|(_, position)| position)
            .collect()
    }

    /// 对应 `relink`：仅允许同尺寸视频源替换，保留当前下载/裁剪设置。
    pub fn relink<T: FFmpegRelinkSource>(&mut self, new_task: &T) -> Result<(), TaskError> {
        let pack_id = new_task.relink_pack_id();
        if !matches!(pack_id, "ffmpeg" | "http" | "github") || self.has_audio() {
            return Err(TaskError::new("该链接不能用于更换"));
        }
        if !new_task.relink_can_use_range() {
            return Err(TaskError::new("该链接不能用于更换"));
        }
        let old_raw_size = if self.raw_file_size > 0 {
            self.raw_file_size
        } else {
            self.task.file_size
        };
        let new_raw_size = new_task.relink_raw_file_size();
        if old_raw_size == 0 || new_raw_size != old_raw_size {
            return Err(TaskError::new("新链接的内容与原任务不同，请重新添加任务"));
        }

        let (url, headers, client_profile, user_agent, subworker_count, last_modified) =
            new_task.relink_http_fields();
        self.video_step.http.url = url.clone();
        self.video_step.http.headers = headers;
        self.video_step.http.client_profile = client_profile;
        self.video_step.http.user_agent = user_agent;
        self.video_step.http.subworker_count = subworker_count;
        self.video_step.http.last_modified = last_modified;

        if let Some((video_data, video_index)) = new_task.relink_video_index() {
            self.video_data = video_data.to_vec();
            self.video_index = Some(video_index.clone());
            self.video_step.header_data = video_data.to_vec();
            self.video_step.container_index = Some(video_index.clone());
        }

        if matches!(
            self.video_step.http.base.status,
            TaskStatus::Running | TaskStatus::Failed
        ) {
            self.video_step.http.base.status = TaskStatus::Paused;
            self.video_step.http.base.error = None;
        }
        if matches!(
            self.ffmpeg_step.base.status,
            TaskStatus::Running | TaskStatus::Failed
        ) {
            self.ffmpeg_step.base.status = TaskStatus::Paused;
            self.ffmpeg_step.base.error = None;
        }
        self.task.url = url;
        self.update_status();
        Ok(())
    }

    pub fn run(&mut self, hooks: RunHooks) -> Result<RunOutcome, TaskError> {
        self.run_with_runtime(hooks, &FFmpegRuntime::default())
    }

    /// 对应通用 `Task.run` 的待执行步骤循环，带运行时注入。
    pub fn run_with_runtime(
        &mut self,
        hooks: RunHooks,
        runtime: &FFmpegRuntime,
    ) -> Result<RunOutcome, TaskError> {
        self.sync_base();
        loop {
            let pending = self.pending_steps();
            let Some(position) = pending.first().copied() else {
                break;
            };
            let output_path = match position {
                0 => Some(self.video_step.output_path()),
                1 if self.audio_step.is_some() => {
                    self.audio_step.as_ref().map(|step| step.output_path())
                }
                _ => {
                    let path = self.ffmpeg_step.output_path();
                    if path.as_os_str().is_empty() {
                        None
                    } else {
                        Some(path)
                    }
                }
            };
            if let Some(output_path) = output_path {
                if let Some(parent) = output_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        if let Err(error) = fs::create_dir_all(parent) {
                            let task_error = TaskError::new("无法创建下载目录：{detail}")
                                .with_param("detail", error);
                            match position {
                                0 => self.video_step.http.base.set_error(task_error.clone()),
                                1 if self.audio_step.is_some() => {
                                    if let Some(audio_step) = self.audio_step.as_mut() {
                                        audio_step.http.base.set_error(task_error.clone());
                                    }
                                }
                                _ => self.ffmpeg_step.base.set_error(task_error.clone()),
                            }
                            self.update_status();
                            return Err(task_error);
                        }
                    }
                }
            }

            let outcome = match position {
                0 => self.video_step.run(hooks.clone()),
                1 if self.audio_step.is_some() => {
                    self.audio_step.as_mut().unwrap().run(hooks.clone())
                }
                _ => {
                    let mut resource_steps: Vec<&FFmpegResourceStep> = vec![&self.video_step];
                    if let Some(audio_step) = &self.audio_step {
                        resource_steps.push(audio_step);
                    }
                    self.ffmpeg_step.run(&resource_steps, &hooks, runtime)
                }
            };

            match outcome {
                Ok(RunOutcome::Completed) => {
                    match position {
                        0 => self.video_step.http.base.set_status(TaskStatus::Completed),
                        1 if self.audio_step.is_some() => {
                            if let Some(audio_step) = self.audio_step.as_mut() {
                                audio_step.http.base.set_status(TaskStatus::Completed);
                            }
                        }
                        _ => self.ffmpeg_step.base.set_status(TaskStatus::Completed),
                    }
                    self.update_status();
                }
                Ok(RunOutcome::Cancelled) => {
                    // 暂停时把其它仍在 Running 的步骤一并置为 Paused。
                    self.set_status(TaskStatus::Paused);
                    return Ok(RunOutcome::Cancelled);
                }
                Err(error) => {
                    match position {
                        0 => {
                            if self.video_step.http.base.error.is_none() {
                                self.video_step.http.base.set_error(error.clone());
                            }
                        }
                        1 if self.audio_step.is_some() => {
                            if let Some(audio_step) = self.audio_step.as_mut() {
                                if audio_step.http.base.error.is_none() {
                                    audio_step.http.base.set_error(error.clone());
                                }
                            }
                        }
                        _ => {
                            if self.ffmpeg_step.base.error.is_none() {
                                self.ffmpeg_step.base.set_error(error.clone());
                            }
                        }
                    }
                    self.update_status();
                    return Err(error);
                }
            }
        }
        let status = self.update_status();
        if status == TaskStatus::Completed {
            delete_path(&self.task.part_path());
        }
        Ok(RunOutcome::Completed)
    }
}

/// relink 可接受的任务来源：FFmpegTask / 普通 HTTP / GitHub（均为单视频、可 Range）。
pub trait FFmpegRelinkSource {
    fn relink_pack_id(&self) -> &str;
    fn relink_can_use_range(&self) -> bool;
    fn relink_raw_file_size(&self) -> u64;
    fn relink_http_fields(&self) -> (String, HashMap<String, String>, String, String, u16, String);
    fn relink_video_index(&self) -> Option<(&[u8], &ContainerIndex)> {
        None
    }
}

impl FFmpegRelinkSource for FFmpegTask {
    fn relink_pack_id(&self) -> &str {
        &self.task.pack_id
    }

    fn relink_can_use_range(&self) -> bool {
        self.video_step.http.can_use_range_requests
    }

    fn relink_raw_file_size(&self) -> u64 {
        if self.raw_file_size > 0 {
            self.raw_file_size
        } else {
            self.task.file_size
        }
    }

    fn relink_http_fields(&self) -> (String, HashMap<String, String>, String, String, u16, String) {
        (
            self.video_step.http.url.clone(),
            self.video_step.http.headers.clone(),
            self.video_step.http.client_profile.clone(),
            self.video_step.http.user_agent.clone(),
            self.video_step.http.subworker_count,
            self.video_step.http.last_modified.clone(),
        )
    }

    fn relink_video_index(&self) -> Option<(&[u8], &ContainerIndex)> {
        match self.video_index.as_ref() {
            Some(index) => Some((&self.video_data, index)),
            None => None,
        }
    }
}

impl FFmpegRelinkSource for BuiltHttpTask {
    fn relink_pack_id(&self) -> &str {
        &self.task.pack_id
    }

    fn relink_can_use_range(&self) -> bool {
        self.step.can_use_range_requests
    }

    fn relink_raw_file_size(&self) -> u64 {
        self.step.file_size.max(0) as u64
    }

    fn relink_http_fields(&self) -> (String, HashMap<String, String>, String, String, u16, String) {
        (
            self.step.url.clone(),
            self.step.headers.clone(),
            self.step.client_profile.clone(),
            self.step.user_agent.clone(),
            self.step.subworker_count,
            self.step.last_modified.clone(),
        )
    }
}

impl FFmpegRelinkSource for super::github::GitHubTask {
    fn relink_pack_id(&self) -> &str {
        &self.task.pack_id
    }

    fn relink_can_use_range(&self) -> bool {
        self.step.step.can_use_range_requests
    }

    fn relink_raw_file_size(&self) -> u64 {
        self.step.step.file_size.max(0) as u64
    }

    fn relink_http_fields(&self) -> (String, HashMap<String, String>, String, String, u16, String) {
        (
            self.step.step.url.clone(),
            self.step.step.headers.clone(),
            self.step.step.client_profile.clone(),
            self.step.step.user_agent.clone(),
            self.step.step.subworker_count,
            self.step.step.last_modified.clone(),
        )
    }
}

// ---------------------------------------------------------------------------
// MergeParser / VideoParser / FFmpegPack（对应 pack.py）
// ---------------------------------------------------------------------------

/// 对应 `pack.py::resolveResourceFile`。
fn resolve_resource_file(options: &ResourceTaskOptions) -> Result<RemoteFile, TaskError> {
    if let Some(file) = &options.base.file {
        return Ok(file.clone());
    }
    if !options.name.is_empty() && options.size > 0 {
        return Ok(RemoteFile::new(
            options.name.clone(),
            options.size,
            options.can_use_range_requests,
            "",
            "",
        ));
    }
    probe(&options.base)
}

fn extension_from_name_or_url(name: &str, url: &str) -> String {
    let candidate = if !name.is_empty() {
        name.to_string()
    } else {
        Url::parse(url)
            .map(|parsed| parsed.path().to_string())
            .unwrap_or_default()
    };
    Path::new(&candidate)
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// 对应 `pack.py::MergeParser`，priority = 60。
#[derive(Clone, Debug, Default)]
pub struct MergeParser;

impl MergeParser {
    pub const PRIORITY: i32 = 60;

    pub fn new() -> Self {
        Self
    }

    pub fn match_merge_options(&self, _options: &MergeTaskOptions) -> bool {
        true
    }

    pub fn parse_merge(&self, options: &MergeTaskOptions) -> Result<FFmpegTask, TaskError> {
        let video_options = options
            .video
            .as_ref()
            .ok_or_else(|| TaskError::new("合并任务缺少视频轨道"))?;
        let audio_options = options
            .audio
            .as_ref()
            .ok_or_else(|| TaskError::new("合并任务缺少音频轨道"))?;

        let video_file = resolve_resource_file(video_options)?;
        let audio_file = resolve_resource_file(audio_options)?;

        let video_ext = {
            let ext = extension_from_name_or_url(&video_file.name, &video_options.base.url);
            if ext.is_empty() {
                "mp4".to_string()
            } else {
                ext
            }
        };
        let audio_ext = {
            let ext = extension_from_name_or_url(&audio_file.name, &audio_options.base.url);
            if ext.is_empty() {
                "m4a".to_string()
            } else {
                ext
            }
        };

        let raw_name = if !video_options.name.is_empty() {
            video_options.name.clone()
        } else {
            video_file.name.clone()
        };
        let stem = to_safe_filename(&raw_name, "merged-media", 200);
        let name = if stem.to_ascii_lowercase().ends_with(".mp4") {
            stem
        } else {
            format!("{stem}.mp4")
        };

        let mut video_data = Vec::new();
        let mut video_index: Option<ContainerIndex> = None;
        if video_file.can_use_range_requests {
            if let Ok(Some((data, index))) = probe_container_index(
                &video_options.base.url,
                video_file.file_size,
                HEAD_PROBE_SIZE,
                &video_options.base.headers,
                &video_options.base.client_profile,
                &video_options.base.user_agent,
                &video_options.base.source_user_agent,
            ) {
                video_data = data;
                video_index = Some(index);
            }
        }

        let mut audio_data = Vec::new();
        let mut audio_index: Option<ContainerIndex> = None;
        if audio_file.can_use_range_requests && video_index.is_some() {
            if let Ok(Some((data, index))) = probe_container_index(
                &audio_options.base.url,
                audio_file.file_size,
                HEAD_PROBE_SIZE,
                &audio_options.base.headers,
                &audio_options.base.client_profile,
                &audio_options.base.user_agent,
                &audio_options.base.source_user_agent,
            ) {
                audio_data = data;
                audio_index = Some(index);
            }
        }

        let total_size = video_file.file_size.max(0) + audio_file.file_size.max(0);
        let duration = video_index
            .as_ref()
            .map(|index| index.duration as i64)
            .unwrap_or(0);

        let video_step = FFmpegResourceStep::new(
            1,
            &video_options.base.url,
            &video_options.base,
            Some(&video_file),
            "video",
            &video_ext,
            video_file.file_size.max(0) as i64,
            video_data.clone(),
            video_index.clone(),
        );
        let audio_step = FFmpegResourceStep::new(
            2,
            &audio_options.base.url,
            &audio_options.base,
            Some(&audio_file),
            "audio",
            &audio_ext,
            audio_file.file_size.max(0) as i64,
            audio_data.clone(),
            audio_index.clone(),
        );
        let mut ffmpeg_step = FFmpegStep::new(3);
        ffmpeg_step.video_extension = video_ext;
        ffmpeg_step.audio_extension = audio_ext;

        Ok(FFmpegTask::from_parsed(
            name,
            video_options.base.url.clone(),
            options.base.output_folder.clone(),
            total_size,
            total_size,
            duration,
            video_data,
            video_index,
            audio_data,
            audio_index,
            video_step,
            Some(audio_step),
            ffmpeg_step,
        ))
    }
}

/// 对应 `pack.py::VideoParser`，priority = 97。
#[derive(Clone, Debug, Default)]
pub struct VideoParser;

impl VideoParser {
    pub const PRIORITY: i32 = 97;

    pub fn new() -> Self {
        Self
    }

    pub fn match_options(&self, options: &TaskOptions) -> bool {
        if !options.is_probed() {
            return false;
        }
        let Some(file) = options.file.as_ref() else {
            return false;
        };
        if !file.can_use_range_requests || file.file_size == 0 {
            return false;
        }
        let suffixes: HashSet<String> = VIDEO_EXTENSIONS
            .iter()
            .map(|value| value.to_string())
            .collect();
        let content_types: HashSet<String> = VIDEO_CONTENT_TYPES
            .iter()
            .map(|value| value.to_string())
            .collect();
        file.match_type(&suffixes, &content_types)
    }

    /// 便捷匹配：ResourceTaskOptions 优先看已知 file / name+size，否则探测。
    pub fn match_resource(&self, options: &ResourceTaskOptions) -> bool {
        let file = if let Some(file) = &options.base.file {
            file.clone()
        } else if !options.name.is_empty() && options.size > 0 {
            RemoteFile::new(
                options.name.clone(),
                options.size,
                options.can_use_range_requests,
                "",
                "",
            )
        } else {
            match probe(&options.base) {
                Ok(file) => file,
                Err(_) => return false,
            }
        };
        if !file.can_use_range_requests || file.file_size == 0 {
            return false;
        }
        let suffixes: HashSet<String> = VIDEO_EXTENSIONS
            .iter()
            .map(|value| value.to_string())
            .collect();
        let content_types: HashSet<String> = VIDEO_CONTENT_TYPES
            .iter()
            .map(|value| value.to_string())
            .collect();
        file.match_type(&suffixes, &content_types)
    }

    fn probe_and_build(
        &self,
        options: &TaskOptions,
        file: &RemoteFile,
        name_override: Option<&str>,
    ) -> Result<FFmpegTask, TaskError> {
        let probed = probe_container_index(
            &options.url,
            file.file_size,
            HEAD_PROBE_SIZE,
            &options.headers,
            &options.client_profile,
            &options.user_agent,
            &options.source_user_agent,
        )?;
        let Some((video_data, video_index)) = probed else {
            return Err(TaskError::new("无法解析视频容器索引"));
        };
        let duration = video_index.duration as i64;
        if duration <= 0 {
            return Err(TaskError::new("视频时长无效"));
        }
        let raw_name = name_override
            .filter(|value| !value.is_empty())
            .unwrap_or(&file.name);
        let name = to_safe_filename(raw_name, "video.mp4", 200);
        let video_ext = {
            let ext = Path::new(&name)
                .extension()
                .map(|value| value.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if ext.is_empty() {
                if video_index.format == "webm" {
                    "webm".to_string()
                } else {
                    "mp4".to_string()
                }
            } else {
                ext
            }
        };
        let video_step = FFmpegResourceStep::new(
            1,
            &options.url,
            options,
            Some(file),
            "video",
            &video_ext,
            file.file_size.max(0) as i64,
            video_data.clone(),
            Some(video_index.clone()),
        );
        let mut ffmpeg_step = FFmpegStep::new(2);
        ffmpeg_step.video_extension = video_ext;
        Ok(FFmpegTask::from_parsed(
            name,
            options.url.clone(),
            options.output_folder.clone(),
            file.file_size,
            file.file_size,
            duration,
            video_data,
            Some(video_index),
            Vec::new(),
            None,
            video_step,
            None,
            ffmpeg_step,
        ))
    }

    pub fn parse(&self, options: &TaskOptions) -> Result<FFmpegTask, TaskError> {
        let file = options
            .file
            .as_ref()
            .ok_or_else(|| TaskError::new("无法解析视频容器索引"))?;
        self.probe_and_build(options, file, None)
    }

    pub fn parse_resource(&self, options: &ResourceTaskOptions) -> Result<FFmpegTask, TaskError> {
        let file = resolve_resource_file(options)?;
        let mut probed = options.base.clone();
        probed.file = Some(file.clone());
        let name_override = if options.name.is_empty() {
            None
        } else {
            Some(options.name.as_str())
        };
        self.probe_and_build(&probed, &file, name_override)
    }
}

/// 对应 `pack.py::FFmpegPack`。
#[derive(Clone, Debug, Default)]
pub struct FFmpegPack;

impl FFmpegPack {
    pub const PACK_ID: &'static str = "ffmpeg";

    pub fn new() -> Self {
        Self
    }

    pub fn pack_id(&self) -> &'static str {
        Self::PACK_ID
    }

    pub fn video_parser(&self) -> VideoParser {
        VideoParser::new()
    }

    pub fn merge_parser(&self) -> MergeParser {
        MergeParser::new()
    }

    pub fn runtime(&self) -> FFmpegRuntime {
        FFmpegRuntime::default()
    }
}

#[cfg(test)]
#[path = "ffmpeg_tests.rs"]
mod tests;

#[cfg(test)]
pub(crate) use tests::build_progressive_mp4;
