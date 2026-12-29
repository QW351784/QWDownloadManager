//! Persepolis 下载引擎核心，逐行移植自 `persepolis/scripts/persepolis_lib_prime.py`。
//!
//! 上游版权：Copyright © 2017-2025 Persepolis contributors / AliReza AmirSamimi
//! 许可证：GPL-3.0（保留原版权声明；修改后的版本按 AGPL-3.0-or-later 发布）。
//!
//! 对应关系：
//! - `Download.__init__`/`createSession` → `AddLinkOptions`/`Download::build_client`
//! - `getFileSize`/`getFileName`/`getFileTag`/`resumingSupport` → `probe`
//! - `createControlFile`/`definePartSizes` → `.persepolis` 控制文件与 64 分片布局
//! - `askForNewPart`/`threadHandler`/`runDownloadThreads`/`saveInfo` → 分段线程池与每秒落盘
//! - `checkDownloadProgress`/`downloadSpeed`/`limitSpeed` → 主监控循环、速率与限速
//! - `downloadPause`/`downloadUnpause`/`downloadStop`/`close` → 控制接口与收尾移动
//! - `tellStatus` → `TellStatus`
//! - `findDownloadPath`/`downloadCompleteAction` → 分类目录与完成移动

use super::utils::{
    convert_time, find_download_path, get_file_name_from_link, header_to_dict, human_readable_size,
    read_cookie_jar, return_new_file_name, sigma_time,
};
use fs2::available_space;
use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_DISPOSITION, CONTENT_LENGTH};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const VERSION: &str = "5.2.0";
const CONTROL_PARTS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartStatus {
    Pending,
    Downloading,
    Complete,
    Error,
    Stopped,
}

impl PartStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Downloading => "downloading",
            Self::Complete => "complete",
            Self::Error => "error",
            Self::Stopped => "stopped",
        }
    }
    pub fn from_str(value: &str) -> Self {
        match value {
            "downloading" => Self::Downloading,
            "complete" => Self::Complete,
            "error" => Self::Error,
            "stopped" => Self::Stopped,
            _ => Self::Pending,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadStatus {
    Waiting,
    Scheduled,
    CreatingDownloadFile,
    Downloading,
    Paused,
    Complete,
    Stopped,
    Error,
}

impl DownloadStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Scheduled => "scheduled",
            Self::CreatingDownloadFile => "creating download file",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Complete => "complete",
            Self::Stopped => "stopped",
            Self::Error => "error",
        }
    }
    pub fn from_str(value: &str) -> Self {
        match value {
            "waiting" => Self::Waiting,
            "scheduled" => Self::Scheduled,
            "creating download file" => Self::CreatingDownloadFile,
            "downloading" => Self::Downloading,
            "paused" => Self::Paused,
            "complete" => Self::Complete,
            "stopped" => Self::Stopped,
            _ => Self::Error,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartInfo {
    pub start: u64,
    pub downloaded: u64,
    pub status: PartStatus,
    pub retry: i32,
}

#[derive(Clone, Debug)]
pub struct AddLinkOptions {
    pub link: String,
    pub name: Option<String>,
    pub download_path: PathBuf,
    pub ip: Option<String>,
    pub port: Option<u16>,
    pub proxy_user: Option<String>,
    pub proxy_passwd: Option<String>,
    pub proxy_type: Option<String>,
    pub download_user: Option<String>,
    pub download_passwd: Option<String>,
    /// 上游 `header` 文本（`Name: value` 逐行）。
    pub header: Option<String>,
    /// QW 任务选项里的 headers map，与 `header` 文本等价合并。
    pub headers: BTreeMap<String, String>,
    pub user_agent: Option<String>,
    pub load_cookies: Option<PathBuf>,
    /// 直接传入的 Cookie 请求头（QW 任务选项 `cookie`）。
    pub cookie_header: Option<String>,
    pub referer: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
}

impl AddLinkOptions {
    pub fn new(link: impl Into<String>, download_path: impl Into<PathBuf>) -> Self {
        Self {
            link: link.into(),
            name: None,
            download_path: download_path.into(),
            ip: None,
            port: None,
            proxy_user: None,
            proxy_passwd: None,
            proxy_type: None,
            download_user: None,
            download_passwd: None,
            header: None,
            headers: BTreeMap::new(),
            user_agent: None,
            load_cookies: None,
            cookie_header: None,
            referer: None,
            start_time: None,
            end_time: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DownloadConfig {
    /// 上游 `settings/timeout`（秒）。
    pub timeout: u64,
    /// 上游 `settings/max-tries`。
    pub retry: u32,
    /// 上游 `settings/retry-wait`。
    pub retry_wait: u64,
    /// 上游 `settings/chunk-size`（KiB）。
    pub chunk_size: usize,
    /// 上游任务 `connections`，最多 64。
    pub connections: u32,
    /// 上游 `settings/dont-check-certificate` 取反。
    pub check_certificate: bool,
    /// 上游 `settings/subfolder == yes`（在默认下载目录时按扩展名分类）。
    pub organize_by_category: bool,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            timeout: 30,
            retry: 5,
            retry_wait: 2,
            chunk_size: 100,
            connections: 8,
            check_certificate: true,
            organize_by_category: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ControlFile {
    #[serde(rename = "ETag")]
    etag: Option<String>,
    file_name: String,
    file_size: Option<u64>,
    number_of_parts: usize,
    /// 注意：保留上游拼写 `download_infromation_list` 以兼容 `.persepolis` 文件。
    download_infromation_list: Vec<(u64, u64, String, i32)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TellStatus {
    pub gid: String,
    pub file_name: String,
    pub status: String,
    pub size: String,
    pub downloaded_size: String,
    pub percent: String,
    pub connections: String,
    pub rate: String,
    pub estimate_time_left: String,
    pub link: String,
    pub error: String,
}

struct Runtime {
    status: Mutex<DownloadStatus>,
    downloaded: AtomicU64,
    file_size: AtomicU64,
    file_name: Mutex<String>,
    file_path: Mutex<PathBuf>,
    control_path: Mutex<PathBuf>,
    parts: Mutex<Vec<PartInfo>>,
    number_of_parts: AtomicUsize,
    number_of_threads: AtomicU32,
    active_connections: AtomicU32,
    finished_threads: AtomicUsize,
    error_message: Mutex<String>,
    etag: Mutex<Option<String>>,
    resuming_support: AtomicBool,
    sleep_for_speed_limiting: Mutex<f64>,
    speed_str: Mutex<String>,
    eta: Mutex<String>,
    percent: AtomicU64,
    file: Mutex<Option<File>>,
    resume_flag: AtomicBool,
}

/// Persepolis `Download` 核心对象。
pub struct Download {
    pub gid: String,
    pub options: AddLinkOptions,
    pub config: DownloadConfig,
    rt: Arc<Runtime>,
    client: Mutex<Option<Client>>,
    request_headers: Mutex<HeaderMap>,
}

impl Download {
    pub fn new(gid: impl Into<String>, options: AddLinkOptions, config: DownloadConfig) -> Self {
        let rt = Arc::new(Runtime {
            status: Mutex::new(DownloadStatus::Waiting),
            downloaded: AtomicU64::new(0),
            file_size: AtomicU64::new(0),
            file_name: Mutex::new(String::new()),
            file_path: Mutex::new(PathBuf::new()),
            control_path: Mutex::new(PathBuf::new()),
            parts: Mutex::new(Vec::new()),
            number_of_parts: AtomicUsize::new(0),
            number_of_threads: AtomicU32::new(config.connections.clamp(1, 64)),
            active_connections: AtomicU32::new(0),
            finished_threads: AtomicUsize::new(0),
            error_message: Mutex::new(String::new()),
            etag: Mutex::new(None),
            resuming_support: AtomicBool::new(false),
            sleep_for_speed_limiting: Mutex::new(0.0),
            speed_str: Mutex::new("0".into()),
            eta: Mutex::new(String::new()),
            percent: AtomicU64::new(0),
            file: Mutex::new(None),
            resume_flag: AtomicBool::new(false),
        });
        Self {
            gid: gid.into(),
            options,
            config,
            rt,
            client: Mutex::new(None),
            request_headers: Mutex::new(HeaderMap::new()),
        }
    }

    pub fn status(&self) -> DownloadStatus {
        self.rt.status.lock().unwrap().clone()
    }

    pub fn set_status(&self, status: DownloadStatus) {
        *self.rt.status.lock().unwrap() = status;
    }

    pub fn file_name(&self) -> String {
        self.rt.file_name.lock().unwrap().clone()
    }

    pub fn file_path(&self) -> PathBuf {
        self.rt.file_path.lock().unwrap().clone()
    }

    pub fn downloaded(&self) -> u64 {
        self.rt.downloaded.load(Ordering::Relaxed)
    }

    pub fn file_size(&self) -> u64 {
        self.rt.file_size.load(Ordering::Relaxed)
    }

    pub fn error_message(&self) -> String {
        self.rt.error_message.lock().unwrap().clone()
    }

    pub fn parts(&self) -> Vec<PartInfo> {
        self.rt.parts.lock().unwrap().clone()
    }

    pub fn number_of_parts(&self) -> usize {
        self.rt.number_of_parts.load(Ordering::Relaxed)
    }

    pub fn number_of_threads(&self) -> u32 {
        self.rt.number_of_threads.load(Ordering::Relaxed)
    }

    pub fn resuming_support(&self) -> bool {
        self.rt.resuming_support.load(Ordering::Relaxed)
    }

    /// 对应 `createSession`：组装默认 UA、Referer、Cookie、自定义头、Basic 认证、代理与 TLS。
    fn build_client(&self) -> Result<(), String> {
        let mut headers = HeaderMap::new();
        let ua = self
            .options
            .user_agent
            .clone()
            .unwrap_or_else(|| format!("PersepolisDM/{VERSION}"));
        headers.insert(
            reqwest::header::USER_AGENT,
            HeaderValue::from_str(&ua).map_err(|e| format!("Request error - {e}"))?,
        );
        if let Some(referer) = self.options.referer.as_deref() {
            if let Ok(value) = HeaderValue::from_str(referer) {
                headers.insert(reqwest::header::REFERER, value);
            }
        }
        let mut custom = self.options.headers.clone();
        if let Some(raw) = self.options.header.as_deref() {
            for (k, v) in header_to_dict(raw) {
                custom.insert(k, v);
            }
        }
        if let Some(cookie) = self.options.cookie_header.as_deref() {
            custom.insert("Cookie".to_string(), cookie.to_string());
        } else if let Some(path) = self.options.load_cookies.as_deref() {
            if let Some(cookie) = read_cookie_jar(path) {
                custom.insert("Cookie".to_string(), cookie);
            }
        }
        if let Some(user) = self.options.download_user.as_deref() {
            use base64::Engine as _;
            let pass = self.options.download_passwd.as_deref().unwrap_or("");
            let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
            if let Ok(value) = HeaderValue::from_str(&format!("Basic {token}")) {
                headers.insert(reqwest::header::AUTHORIZATION, value);
            }
        }
        for (name, value) in custom {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                headers.insert(name, value);
            }
        }

        let mut builder = Client::builder()
            .redirect(Policy::limited(10))
            .timeout(Duration::from_secs(self.config.timeout.max(1)))
            .danger_accept_invalid_certs(!self.config.check_certificate)
            .default_headers(headers.clone());
        if let Some(ip) = self.options.ip.as_deref() {
            let port = self.options.port.unwrap_or(0);
            let scheme = if self.options.proxy_type.as_deref() == Some("socks5") {
                "socks5"
            } else {
                "http"
            };
            let url = format!("{scheme}://{ip}:{port}");
            let mut proxy =
                reqwest::Proxy::all(&url).map_err(|e| format!("Connection error - {e}"))?;
            if let Some(user) = self.options.proxy_user.as_deref() {
                proxy = proxy.basic_auth(user, self.options.proxy_passwd.as_deref().unwrap_or(""));
            }
            builder = builder.proxy(proxy);
        }
        let client = builder
            .build()
            .map_err(|e| format!("Request error - {e}"))?;
        *self.client.lock().unwrap() = Some(client);
        *self.request_headers.lock().unwrap() = headers;
        Ok(())
    }

    fn client(&self) -> Result<Client, String> {
        self.client
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "Request error - session not initialized".to_string())
    }

    fn build_headers(&self, range: Option<String>) -> Result<HeaderMap, String> {
        let mut headers = self.request_headers.lock().unwrap().clone();
        if let Some(range) = range {
            headers.insert(
                reqwest::header::RANGE,
                HeaderValue::from_str(&range).map_err(|e| format!("Request error - {e}"))?,
            );
        }
        Ok(headers)
    }

    /// 对应 `getFileSize` + `getFileName` + `getFileTag` + `resumingSupport`。
    fn probe(&self) -> Result<(), String> {
        let client = self.client()?;
        let response = client
            .head(&self.options.link)
            .send()
            .map_err(classify_error)?;
        let headers = response.headers().clone();
        if !response.status().is_success() && headers.get(CONTENT_LENGTH).is_none() {
            return Err(format!(
                "HTTP error - status {}",
                response.status().as_u16()
            ));
        }
        let size = headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .ok_or_else(|| "Error - content-length header missing".to_string())?;
        self.rt.file_size.store(size, Ordering::Relaxed);

        let range_ok = headers
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim() == "bytes")
            .unwrap_or(false);
        self.rt.resuming_support.store(range_ok, Ordering::Relaxed);

        let mut file_name = get_file_name_from_link(&self.options.link);
        if let Some(name) = self.options.name.as_deref().filter(|n| !n.is_empty()) {
            file_name = name.to_string();
        } else if let Some(cd) = headers
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
        {
            if cd.contains("filename") {
                if let Some((_, rest)) = cd.rsplit_once("filename=") {
                    file_name = rest.trim().to_string();
                }
            }
        }
        if file_name.is_empty() {
            file_name = self
                .options
                .link
                .rsplit('/')
                .next()
                .unwrap_or("download")
                .to_string();
        }
        *self.rt.file_name.lock().unwrap() = file_name;
        *self.rt.etag.lock().unwrap() = headers
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Ok(())
    }

    fn path(&self) -> PathBuf {
        self.options.download_path.join(self.file_name())
    }

    /// 对应 `createControlFile`：`.persepolis` 控制文件、ETag/大小续传判定、重名与预分配。
    fn create_control_file(&self) -> Result<bool, String> {
        if let Err(e) = std::fs::create_dir_all(&self.options.download_path) {
            return Err(format!("Error - {e}"));
        }
        let mut file_name = self.file_name();
        let mut file_path = self.options.download_path.join(&file_name);
        let mut control_path = self
            .options
            .download_path
            .join(format!("{file_name}.persepolis"));
        let mut resume = false;
        let mut rename = false;

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&control_path)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                match std::fs::read_to_string(&control_path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<ControlFile>(&s).ok())
                {
                    Some(data) => {
                        let same = if data.etag.is_some() {
                            data.etag == *self.rt.etag.lock().unwrap()
                        } else if let Some(size) = data.file_size {
                            size == self.file_size()
                        } else {
                            false
                        };
                        if same {
                            resume = true;
                        } else {
                            resume = false;
                            rename = true;
                        }
                    }
                    None => resume = false,
                }
            }
            Err(e) => return Err(format!("Error - {e}")),
        }

        if !self.resuming_support() {
            resume = false;
        }
        let mut download_file_exists = file_path.is_file();
        if rename && download_file_exists {
            download_file_exists = false;
            file_name = return_new_file_name(&self.options.download_path, &file_name);
            file_path = self.options.download_path.join(&file_name);
            control_path = self
                .options
                .download_path
                .join(format!("{file_name}.persepolis"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&control_path)
            {
                Ok(_) => {}
                Err(_) => resume = false,
            }
        }
        *self.rt.file_name.lock().unwrap() = file_name;
        *self.rt.file_path.lock().unwrap() = file_path.clone();
        *self.rt.control_path.lock().unwrap() = control_path;

        let create_download_file = if resume && download_file_exists {
            false
        } else {
            if resume {
                resume = false;
            }
            true
        };
        if create_download_file {
            if self.file_size() > 0 {
                if let Ok(space) = available_space(&self.options.download_path) {
                    if space < self.file_size() {
                        return Ok(false);
                    }
                } else {
                    return Ok(false);
                }
            }
            let file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&file_path)
                .map_err(|e| format!("Error - {e}"))?;
            if self.file_size() > 0 {
                file.set_len(self.file_size())
                    .map_err(|e| format!("Error - {e}"))?;
            }
            *self.rt.file.lock().unwrap() = Some(file);
        }
        // 暂存 resume 标记：用 downloaded 初始值 >0 表示需从控制文件加载；由 define_part_sizes 读取。
        self.rt.resume_flag.store(resume, Ordering::Relaxed);
        Ok(true)
    }

    /// 对应 `definePartSizes`：64 分片布局或控制文件恢复。
    fn define_part_sizes(&self) {
        let file_size = self.file_size();
        let resume = self.rt.resume_flag.load(Ordering::Relaxed);
        let mut parts = Vec::with_capacity(CONTROL_PARTS);
        let mut number_of_parts;
        let mut downloaded = 0u64;
        if resume {
            let control = self.rt.control_path.lock().unwrap().clone();
            let data: Option<ControlFile> = std::fs::read_to_string(control)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok());
            if let Some(data) = data {
                number_of_parts = data.number_of_parts.min(CONTROL_PARTS);
                for i in 0..number_of_parts {
                    if let Some((start, dled, status, _retry)) =
                        data.download_infromation_list.get(i)
                    {
                        let mut status = PartStatus::from_str(status);
                        if status != PartStatus::Complete {
                            status = PartStatus::Pending;
                        }
                        if status != PartStatus::Complete {
                            parts.push(PartInfo {
                                start: *start,
                                downloaded: *dled,
                                status,
                                retry: -1,
                            });
                        } else {
                            parts.push(PartInfo {
                                start: *start,
                                downloaded: *dled,
                                status,
                                retry: -1,
                            });
                        }
                        downloaded += *dled;
                    }
                }
                if parts.len() < number_of_parts {
                    number_of_parts = parts.len();
                }
            } else {
                number_of_parts = 0;
            }
        } else {
            number_of_parts = 0;
        }

        if !resume || number_of_parts == 0 {
            parts.clear();
            if file_size > 0 {
                let part_size = file_size / CONTROL_PARTS as u64;
                if part_size >= 1024 * 1024 {
                    number_of_parts = CONTROL_PARTS;
                    for i in 0..CONTROL_PARTS {
                        parts.push(PartInfo {
                            start: i as u64 * part_size,
                            downloaded: 0,
                            status: PartStatus::Pending,
                            retry: -1,
                        });
                    }
                } else {
                    number_of_parts = ((file_size - 1) / (1024 * 1024) + 1) as usize;
                    let threads = number_of_parts as u32;
                    self.rt.number_of_threads.store(threads, Ordering::Relaxed);
                    for i in 0..number_of_parts {
                        parts.push(PartInfo {
                            start: i as u64 * 1024 * 1024,
                            downloaded: 0,
                            status: PartStatus::Pending,
                            retry: -1,
                        });
                    }
                }
            } else {
                number_of_parts = 1;
                self.rt.number_of_threads.store(1, Ordering::Relaxed);
                parts.push(PartInfo {
                    start: 0,
                    downloaded: 0,
                    status: PartStatus::Pending,
                    retry: -1,
                });
            }
        }
        // 不存储 64 个 complete 占位分片；控制文件写出时补齐到 64 个保持上游格式。
        *self.rt.parts.lock().unwrap() = parts;
        self.rt
            .number_of_parts
            .store(number_of_parts, Ordering::Relaxed);
        self.rt.downloaded.store(downloaded, Ordering::Relaxed);
    }

    /// 对应 `askForNewPart`。
    fn ask_for_new_part(&self) -> Option<usize> {
        let mut parts = self.rt.parts.lock().unwrap();
        let n = self.rt.number_of_parts.load(Ordering::Relaxed);
        for i in 0..n {
            if let Some(part) = parts.get_mut(i) {
                if part.status != PartStatus::Complete
                    && part.status != PartStatus::Downloading
                    && part.retry != self.config.retry as i32
                {
                    part.status = PartStatus::Downloading;
                    part.retry += 1;
                    if part.retry < 0 {
                        part.retry = 0;
                    }
                    return Some(i);
                }
            }
        }
        None
    }

    fn part_size(&self, idx: usize) -> u64 {
        let file_size = self.file_size();
        let parts = self.rt.parts.lock().unwrap();
        let start = parts.get(idx).map(|p| p.start).unwrap_or(0);
        if idx + 1 < self.rt.number_of_parts.load(Ordering::Relaxed) {
            let next = parts.get(idx + 1).map(|p| p.start).unwrap_or(file_size);
            next.saturating_sub(start)
        } else {
            // 上游最后一片公式少 1 字节；这里按 Range 实际包含两端修正，保证文件完整。
            file_size.saturating_sub(start)
        }
    }

    fn wait_if_paused(&self) -> bool {
        loop {
            match self.status() {
                DownloadStatus::Paused => thread::sleep(Duration::from_millis(100)),
                DownloadStatus::Downloading => return true,
                _ => return false,
            }
        }
    }

    /// 对应 `threadHandler` 的单个分片下载。
    fn run_part(&self, idx: usize) {
        let file_size = self.file_size();
        let (part_start, part_downloaded) = {
            let parts = self.rt.parts.lock().unwrap();
            let p = parts.get(idx).unwrap();
            (p.start, p.downloaded)
        };
        let part_bytes = self.part_size(idx);
        let result = if file_size > 0 {
            self.download_known_part(idx, part_start, part_downloaded, part_bytes)
        } else {
            self.download_unknown_part(idx, part_downloaded)
        };
        match result {
            Ok(completed) => {
                let mut parts = self.rt.parts.lock().unwrap();
                if let Some(p) = parts.get_mut(idx) {
                    if completed {
                        p.status = PartStatus::Complete;
                    } else if p.status != PartStatus::Stopped {
                        p.status = PartStatus::Error;
                    }
                }
            }
            Err(err) => {
                if !err.is_empty() {
                    *self.rt.error_message.lock().unwrap() = err;
                }
                let mut parts = self.rt.parts.lock().unwrap();
                if let Some(p) = parts.get_mut(idx) {
                    if p.status != PartStatus::Stopped {
                        p.status = PartStatus::Error;
                    }
                }
            }
        }
    }

    fn download_known_part(
        &self,
        idx: usize,
        part_start: u64,
        mut downloaded_part: u64,
        part_size: u64,
    ) -> Result<bool, String> {
        let start = part_start + downloaded_part;
        let end = part_start + part_size.saturating_sub(1);
        let client = self.client()?;
        let headers = self.build_headers(Some(format!("bytes={start}-{end}")))?;
        let mut response = client
            .get(&self.options.link)
            .headers(headers)
            .send()
            .map_err(classify_error)?;
        let status = response.status();
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(downloaded_part == part_size);
        }
        if status == reqwest::StatusCode::OK && start > 0 {
            return Err("HTTP error - server ignored Range".to_string());
        }
        if !status.is_success() {
            return Err(format!("HTTP error - status {}", status.as_u16()));
        }
        let chunk = self.config.chunk_size.max(1) * 1024;
        let mut buf = vec![0u8; chunk];
        let file_path = self.file_path();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file_path)
            .map_err(|e| format!("Error - {e}"))?;
        let mut written = 0u64;
        loop {
            if !self.wait_if_paused() {
                let mut parts = self.rt.parts.lock().unwrap();
                if let Some(p) = parts.get_mut(idx) {
                    p.status = PartStatus::Stopped;
                }
                return Ok(false);
            }
            let remaining = part_size.saturating_sub(downloaded_part);
            if remaining == 0 {
                return Ok(true);
            }
            let want = (remaining as usize).min(buf.len());
            let n = response.read_http(&mut buf[..want])?;
            if n == 0 {
                return Ok(downloaded_part == part_size);
            }
            let n = n as u64;
            if *self.rt.status.lock().unwrap() != DownloadStatus::Downloading
                && *self.rt.status.lock().unwrap() != DownloadStatus::Paused
            {
                let mut parts = self.rt.parts.lock().unwrap();
                if let Some(p) = parts.get_mut(idx) {
                    p.status = PartStatus::Stopped;
                }
                return Ok(false);
            }
            file.seek(SeekFrom::Start(start + written))
                .map_err(|e| format!("Error - {e}"))?;
            file.write_all(&buf[..n as usize])
                .map_err(|e| format!("Error - {e}"))?;
            written += n;
            downloaded_part += n;
            {
                let mut parts = self.rt.parts.lock().unwrap();
                if let Some(p) = parts.get_mut(idx) {
                    p.downloaded = downloaded_part;
                }
            }
            self.rt.downloaded.fetch_add(n, Ordering::Relaxed);
            self.sleep_for_speed_limit();
            if downloaded_part >= part_size {
                return Ok(true);
            }
        }
    }

    fn download_unknown_part(&self, idx: usize, downloaded_part: u64) -> Result<bool, String> {
        let start = if self.resuming_support() {
            downloaded_part
        } else {
            0
        };
        let client = self.client()?;
        let headers = self.build_headers(Some(format!("bytes={start}-")))?;
        let mut response = client
            .get(&self.options.link)
            .headers(headers)
            .send()
            .map_err(classify_error)?;
        if !response.status().is_success() {
            return Err(format!(
                "HTTP error - status {}",
                response.status().as_u16()
            ));
        }
        let chunk = self.config.chunk_size.max(1) * 1024;
        let mut buf = vec![0u8; chunk];
        let mut pos = start;
        let file_path = self.file_path();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file_path)
            .map_err(|e| format!("Error - {e}"))?;
        loop {
            if !self.wait_if_paused() {
                let mut parts = self.rt.parts.lock().unwrap();
                if let Some(p) = parts.get_mut(idx) {
                    p.status = PartStatus::Stopped;
                }
                return Ok(false);
            }
            let n = response.read_http(&mut buf)?;
            if n == 0 {
                break;
            }
            file.seek(SeekFrom::Start(pos))
                .map_err(|e| format!("Error - {e}"))?;
            file.write_all(&buf[..n])
                .map_err(|e| format!("Error - {e}"))?;
            pos += n as u64;
            {
                let mut parts = self.rt.parts.lock().unwrap();
                if let Some(p) = parts.get_mut(idx) {
                    p.downloaded = pos;
                }
            }
            self.rt.downloaded.fetch_add(n as u64, Ordering::Relaxed);
            self.sleep_for_speed_limit();
        }
        // 上游 unknown-size 分支在流结束后把 file_size 设为 downloaded_size。
        self.rt
            .file_size
            .store(self.downloaded(), Ordering::Relaxed);
        Ok(true)
    }

    fn sleep_for_speed_limit(&self) {
        let secs = *self.rt.sleep_for_speed_limiting.lock().unwrap();
        if secs > 0.0 {
            thread::sleep(Duration::from_secs_f64(secs));
        }
    }

    /// 对应 `limitSpeed(limit_value)`：`(10 - value) * 0.005 * active_connections`。
    pub fn limit_speed(&self, limit_value: f64) {
        let active = self.rt.active_connections.load(Ordering::Relaxed) as f64;
        let sleep = ((10.0 - limit_value) * 0.005 * active).max(0.0);
        *self.rt.sleep_for_speed_limiting.lock().unwrap() = sleep;
    }

    fn snapshot_control(&self) -> ControlFile {
        let parts = self.rt.parts.lock().unwrap();
        let n = self.rt.number_of_parts.load(Ordering::Relaxed);
        let mut list: Vec<(u64, u64, String, i32)> = parts
            .iter()
            .take(n)
            .map(|p| {
                (
                    p.start,
                    p.downloaded,
                    p.status.as_str().to_string(),
                    p.retry,
                )
            })
            .collect();
        let file_size = self.file_size();
        while list.len() < CONTROL_PARTS {
            list.push((
                file_size.saturating_sub(1),
                0,
                PartStatus::Complete.as_str().to_string(),
                -1,
            ));
        }
        ControlFile {
            etag: self.rt.etag.lock().unwrap().clone(),
            file_name: self.file_name(),
            file_size: if file_size > 0 { Some(file_size) } else { None },
            number_of_parts: n,
            download_infromation_list: list,
        }
    }

    fn write_control(&self) {
        let control = self.rt.control_path.lock().unwrap().clone();
        if control.as_os_str().is_empty() {
            return;
        }
        if let Ok(json) = serde_json::to_vec_pretty(&self.snapshot_control()) {
            let _ = std::fs::write(control, json);
        }
    }

    /// 对应 `downloadSpeed`：每 2 秒计算速度与 ETA。
    fn run_speed_thread(self: &Arc<Self>, stop: Arc<AtomicBool>) {
        let this = self.clone();
        thread::spawn(move || {
            let mut last_value = this.downloaded();
            let mut end_time = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let status = this.status();
                if status != DownloadStatus::Downloading && status != DownloadStatus::Paused {
                    break;
                }
                thread::sleep(Duration::from_secs(2));
                let elapsed = end_time.elapsed().as_secs_f64().max(0.0001);
                let current = this.downloaded();
                let delta = current.saturating_sub(last_value) as f64;
                let (value, unit) = human_readable_size(delta, "speed");
                let parsed: f64 = value.parse().unwrap_or(0.0);
                let speed = (parsed / elapsed * 100.0).round() / 100.0;
                *this.rt.speed_str.lock().unwrap() = format!("{speed} {unit}/s");
                let eta_second = if delta > 0.0 {
                    (this.file_size().saturating_sub(current) as f64) / (delta / elapsed)
                } else {
                    0.0
                };
                *this.rt.eta.lock().unwrap() = convert_time(eta_second);
                last_value = current;
                end_time = Instant::now();
            }
        });
    }

    /// 对应 `start()`：探测、建控制文件、分片、并发下载、监控收尾。
    pub fn start(self: &Arc<Self>) -> Result<(), String> {
        self.build_client()?;
        if self
            .options
            .start_time
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_some()
        {
            *self.rt.status.lock().unwrap() = DownloadStatus::Scheduled;
            self.wait_start_time();
        }
        if self.status() == DownloadStatus::Stopped {
            return Ok(());
        }
        *self.rt.status.lock().unwrap() = DownloadStatus::CreatingDownloadFile;
        if let Err(e) = self.probe() {
            *self.rt.error_message.lock().unwrap() = e.clone();
            *self.rt.status.lock().unwrap() = DownloadStatus::Error;
            return Err(e);
        }
        if let Some(end_time) = self.options.end_time.clone().filter(|s| !s.is_empty()) {
            let this = self.clone();
            thread::spawn(move || this.watch_end_time(&end_time));
        }
        if !self.create_control_file()? {
            *self.rt.status.lock().unwrap() = DownloadStatus::Error;
            return Err("Error - not enough free space".to_string());
        }
        if self.status() == DownloadStatus::Stopped {
            return Ok(());
        }
        *self.rt.status.lock().unwrap() = DownloadStatus::Downloading;
        self.define_part_sizes();
        if !self.resuming_support() {
            // 上游将非 Range 服务降为单线程；这里同样只启动一个 worker，
            // 并在 define 后强制单分片流式写入，避免并发覆盖同一文件。
            self.enforce_single_stream();
        }
        let threads = self.number_of_threads().clamp(1, 64) as usize;
        self.rt
            .active_connections
            .store(threads as u32, Ordering::Relaxed);
        self.rt.finished_threads.store(0, Ordering::Relaxed);
        let speed_stop = Arc::new(AtomicBool::new(false));
        self.run_speed_thread(speed_stop.clone());

        let mut handles = Vec::new();
        for _ in 0..threads {
            let this = self.clone();
            handles.push(thread::spawn(move || {
                while this.status() == DownloadStatus::Downloading
                    || this.status() == DownloadStatus::Paused
                {
                    if !this.wait_if_paused() {
                        break;
                    }
                    let Some(idx) = this.ask_for_new_part() else {
                        break;
                    };
                    this.run_part(idx);
                }
                this.rt.finished_threads.fetch_add(1, Ordering::Relaxed);
                this.rt.active_connections.fetch_sub(1, Ordering::Relaxed);
            }));
        }
        // 对应 `saveInfo`：每秒原子写出控制文件。
        let this = self.clone();
        let saver = thread::spawn(move || loop {
            let status = this.status();
            if status != DownloadStatus::Downloading && status != DownloadStatus::Paused {
                break;
            }
            this.write_control();
            thread::sleep(Duration::from_secs(1));
        });

        // 对应 `checkDownloadProgress` 主循环。
        loop {
            let status = self.status();
            if status != DownloadStatus::Downloading && status != DownloadStatus::Paused {
                break;
            }
            self.update_progress();
            if self.all_parts_complete() {
                *self.rt.status.lock().unwrap() = DownloadStatus::Complete;
                break;
            }
            if self.rt.finished_threads.load(Ordering::Relaxed) >= threads {
                if self.all_parts_complete() {
                    *self.rt.status.lock().unwrap() = DownloadStatus::Complete;
                } else if self.status() != DownloadStatus::Stopped
                    && self.status() != DownloadStatus::Paused
                {
                    *self.rt.status.lock().unwrap() = DownloadStatus::Error;
                }
                // Paused 且 worker 已退出：等待 unpause 或 stop；若 stop 则退出。
                if self.status() == DownloadStatus::Paused {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        for h in handles {
            let _ = h.join();
        }
        speed_stop.store(true, Ordering::Relaxed);
        let _ = saver.join();
        self.update_progress();
        let final_status = self.status();
        if final_status == DownloadStatus::Complete {
            self.update_progress();
            let control = self.rt.control_path.lock().unwrap().clone();
            let _ = std::fs::remove_file(control);
            self.finalize_complete();
        } else if final_status != DownloadStatus::Stopped {
            *self.rt.status.lock().unwrap() = DownloadStatus::Error;
        }
        Ok(())
    }

    fn enforce_single_stream(&self) {
        let mut parts = self.rt.parts.lock().unwrap();
        if parts.is_empty() {
            return;
        }
        parts[0].start = 0;
        parts[0].downloaded = 0;
        parts[0].status = PartStatus::Pending;
        parts[0].retry = -1;
        let first_size = self.file_size();
        // 单流时一个 worker 负责整个文件；令后续分片不参与（number_of_parts = 1）。
        let _ = first_size;
        parts.truncate(1);
        drop(parts);
        self.rt.number_of_parts.store(1, Ordering::Relaxed);
        self.rt.number_of_threads.store(1, Ordering::Relaxed);
        self.rt.downloaded.store(0, Ordering::Relaxed);
    }

    fn all_parts_complete(&self) -> bool {
        let n = self.rt.number_of_parts.load(Ordering::Relaxed);
        let parts = self.rt.parts.lock().unwrap();
        n > 0
            && parts
                .iter()
                .take(n)
                .all(|p| p.status == PartStatus::Complete)
    }

    fn update_progress(&self) {
        let size = self.file_size();
        if size > 0 {
            let pct = ((self.downloaded() as f64 / size as f64) * 100.0) as u64;
            self.rt.percent.store(pct.min(100), Ordering::Relaxed);
        }
        if self.status() == DownloadStatus::Complete {
            self.rt.percent.store(100, Ordering::Relaxed);
            *self.rt.eta.lock().unwrap() = "0s".into();
        }
    }

    fn wait_start_time(&self) {
        let Some(start) = self.options.start_time.as_deref().and_then(sigma_time) else {
            return;
        };
        while self.status() == DownloadStatus::Scheduled {
            if current_sigma_time() == start {
                *self.rt.status.lock().unwrap() = DownloadStatus::Waiting;
                break;
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    fn watch_end_time(self: Arc<Self>, end_time: &str) {
        let Some(end) = sigma_time(end_time) else {
            return;
        };
        while self.status() != DownloadStatus::Stopped && self.status() != DownloadStatus::Error {
            if current_sigma_time() == end {
                self.stop();
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    /// 对应 `downloadCompleteAction`：完成时按分类目录移动并重名保护。
    fn finalize_complete(&self) {
        let current = self.file_path();
        if !self.config.organize_by_category {
            return;
        }
        let new_dir = find_download_path(&self.file_name(), &self.options.download_path, true);
        if let Err(e) = std::fs::create_dir_all(&new_dir) {
            let _ = e;
            return;
        }
        let new_name = return_new_file_name(&new_dir, &self.file_name());
        let target = new_dir.join(&new_name);
        if std::fs::rename(&current, &target).is_err() {
            if std::fs::copy(&current, &target).is_ok() {
                let _ = std::fs::remove_file(&current);
            } else {
                return;
            }
        }
        *self.rt.file_name.lock().unwrap() = new_name;
        *self.rt.file_path.lock().unwrap() = target;
    }

    pub fn pause(&self) {
        let mut status = self.rt.status.lock().unwrap();
        if *status == DownloadStatus::Downloading || *status == DownloadStatus::Scheduled {
            *status = DownloadStatus::Paused;
        }
    }

    pub fn unpause(&self) {
        let mut status = self.rt.status.lock().unwrap();
        if *status == DownloadStatus::Paused {
            *status = DownloadStatus::Downloading;
        }
    }

    /// 对应 `downloadStop`：停止并保留控制文件（除非已经完成）。
    pub fn stop(&self) {
        let mut status = self.rt.status.lock().unwrap();
        if *status != DownloadStatus::Complete && *status != DownloadStatus::Error {
            *status = DownloadStatus::Stopped;
        }
    }

    /// 对应 `tellStatus` 的字典字段（上游 `Download.tellStatus()`）。
    pub fn tell_status(&self) -> TellStatus {
        let downloaded = self.downloaded();
        let (d_value, d_unit) = human_readable_size(downloaded as f64, "file_size");
        let (s_value, s_unit) = if self.file_size() > 0 {
            human_readable_size(self.file_size() as f64, "file_size")
        } else {
            (String::new(), String::new())
        };
        let eta = self.rt.eta.lock().unwrap().clone();
        TellStatus {
            gid: self.gid.clone(),
            file_name: self.file_name(),
            status: self.status().as_str().to_string(),
            size: format!("{s_value} {s_unit}"),
            downloaded_size: format!("{d_value} {d_unit}"),
            percent: format!("{}%", self.rt.percent.load(Ordering::Relaxed)),
            connections: self
                .rt
                .active_connections
                .load(Ordering::Relaxed)
                .to_string(),
            rate: self.rt.speed_str.lock().unwrap().clone(),
            estimate_time_left: if eta == "0s" { String::new() } else { eta },
            link: self.options.link.clone(),
            error: self.error_message(),
        }
    }
}

fn classify_error(err: reqwest::Error) -> String {
    if err.is_timeout() {
        format!("Timeout error - {err}")
    } else if err.is_connect() {
        format!("Connection error - {err}")
    } else if err.is_request() {
        format!("Request error - {err}")
    } else {
        format!("HTTP error - {err}")
    }
}

fn current_sigma_time() -> i64 {
    use chrono::Timelike;
    let now = chrono::Local::now();
    now.hour() as i64 * 60 + now.minute() as i64
}

trait ReadExt {
    fn read_http(&mut self, buf: &mut [u8]) -> Result<usize, String>;
}
impl ReadExt for Response {
    fn read_http(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        Read::read(self, buf).map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut {
                format!("Timeout error - {e}")
            } else {
                format!("Connection error - {e}")
            }
        })
    }
}
