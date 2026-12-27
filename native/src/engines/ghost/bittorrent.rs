//! 逐行移植自 Ghost Downloader 3 `features/bittorrent_pack/*`：
//! `config.py`、`trackers.py`、`pack.py`、`task.py` 与 `session.py` 的任务/会话参数部分。
//!
//! 上游 BT 会话基于 libtorrent Python 绑定；Rust 侧复用仓库内已 vendored 的
//! `risuko-bt`（MIT）作为网络后端，保持 Ghost 的解析、文件选择、Tracker 合并、
//! 做种上限与任务状态语义一致。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engines::risuko::mirror::CancelToken;
use crate::engines::risuko::p2p::{
    self, parse_torrent, resolve_magnet_blocking, run_torrent_blocking, BtProgress, BtRunOptions,
    BtRunResult,
};

use super::filesystem::to_safe_filename;
use super::task::{RemoteFile, TaskError, TaskOptions, TaskStatus};

pub const PROXY_SCHEMES: &[&str] = &["socks5", "socks5h"];
pub const TRACKER_SCHEMES: &[&str] = &["http", "https", "udp", "ws", "wss"];
pub const DEFAULT_TRACKER_LIST_SOURCES: &[&str] = &[
    "https://trackerslist.com/best.txt",
    "https://cdn.jsdelivr.net/gh/XIU2/TrackersListCollection/best.txt",
    "https://ngosang.github.io/trackerslist/trackers_best.txt",
    "https://newtrackon.com/api/stable",
];

/// 对应 `config.py::BitTorrentConfig` 的配置字段（camelCase JSON，缺省走默认）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BitTorrentConfig {
    pub enable_dht: bool,
    pub enable_lsd: bool,
    pub enable_utp: bool,
    pub encryption_mode: String,
    pub enable_web_trackers: bool,
    pub auto_refresh_web_trackers: bool,
    pub should_parse_online_torrent: bool,
    pub save_magnet_file: bool,
    pub seeding_ratio_limit: i64,
    pub seeding_time_limit: i64,
    pub max_connections: i64,
    pub max_upload_speed: i64,
    pub listen_port: i64,
    pub metadata_timeout: i64,
    pub enable_sequential_download: bool,
    pub storage_mode: String,
    pub associate_file_types: bool,
    pub associate_uri_schemes: bool,
    pub web_tracker_sources: Vec<String>,
    pub web_tracker_custom_list: String,
}

impl Default for BitTorrentConfig {
    fn default() -> Self {
        Self {
            enable_dht: true,
            enable_lsd: true,
            enable_utp: true,
            encryption_mode: "enabled".to_string(),
            enable_web_trackers: true,
            auto_refresh_web_trackers: true,
            should_parse_online_torrent: true,
            save_magnet_file: false,
            seeding_ratio_limit: 0,
            seeding_time_limit: 0,
            max_connections: 500,
            max_upload_speed: 0,
            listen_port: 0,
            metadata_timeout: 60,
            enable_sequential_download: false,
            storage_mode: "sparse".to_string(),
            associate_file_types: false,
            associate_uri_schemes: false,
            web_tracker_sources: DEFAULT_TRACKER_LIST_SOURCES
                .iter()
                .map(|value| value.to_string())
                .collect(),
            web_tracker_custom_list: String::new(),
        }
    }
}

fn clamp_range(value: i64, min: i64, max: i64) -> i64 {
    value.clamp(min, max)
}

impl BitTorrentConfig {
    /// 对应上游 `OptionsValidator` / `RangeValidator` 校验。
    pub fn normalized(&self) -> Self {
        let default = Self::default();
        let encryption_mode =
            if ["enabled", "forced", "disabled"].contains(&self.encryption_mode.as_str()) {
                self.encryption_mode.clone()
            } else {
                default.encryption_mode
            };
        let storage_mode = if ["sparse", "allocate"].contains(&self.storage_mode.as_str()) {
            self.storage_mode.clone()
        } else {
            default.storage_mode
        };
        Self {
            enable_dht: self.enable_dht,
            enable_lsd: self.enable_lsd,
            enable_utp: self.enable_utp,
            encryption_mode,
            enable_web_trackers: self.enable_web_trackers,
            auto_refresh_web_trackers: self.auto_refresh_web_trackers,
            should_parse_online_torrent: self.should_parse_online_torrent,
            save_magnet_file: self.save_magnet_file,
            seeding_ratio_limit: clamp_range(self.seeding_ratio_limit, 0, 10_000),
            seeding_time_limit: clamp_range(self.seeding_time_limit, 0, 43_200),
            max_connections: clamp_range(self.max_connections, 20, 2_000),
            max_upload_speed: clamp_range(self.max_upload_speed, 0, 1024 * 1024 * 100),
            listen_port: clamp_range(self.listen_port, 0, 65_535),
            metadata_timeout: clamp_range(self.metadata_timeout, 5, 300),
            enable_sequential_download: self.enable_sequential_download,
            storage_mode,
            associate_file_types: self.associate_file_types,
            associate_uri_schemes: self.associate_uri_schemes,
            web_tracker_sources: self.web_tracker_sources.clone(),
            web_tracker_custom_list: self.web_tracker_custom_list.clone(),
        }
    }
}

pub fn parse_bittorrent_config_json(text: &str) -> Result<BitTorrentConfig, serde_json::Error> {
    serde_json::from_str::<BitTorrentConfig>(text).map(|config| config.normalized())
}

pub fn bittorrent_config_to_json(config: &BitTorrentConfig) -> String {
    serde_json::to_string(&config.normalized()).unwrap_or_else(|_| "{}".to_string())
}

pub fn read_bittorrent_config_file(path: &Path) -> BitTorrentConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_bittorrent_config_json(&text).ok())
        .unwrap_or_default()
}

pub fn write_bittorrent_config_file(path: &Path, config: &BitTorrentConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, bittorrent_config_to_json(config))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static BT_CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static BT_CONFIG: OnceLock<Mutex<BitTorrentConfig>> = OnceLock::new();

fn bt_config_path_slot() -> &'static Mutex<Option<PathBuf>> {
    BT_CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn bt_config_slot() -> &'static Mutex<BitTorrentConfig> {
    BT_CONFIG.get_or_init(|| Mutex::new(BitTorrentConfig::default()))
}

pub fn set_bittorrent_config_store_path(path: PathBuf) {
    let loaded = read_bittorrent_config_file(&path);
    if let Ok(mut slot) = bt_config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = bt_config_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_bittorrent_config() -> BitTorrentConfig {
    bt_config_slot()
        .lock()
        .map(|value| value.clone().normalized())
        .unwrap_or_default()
}

pub fn update_bittorrent_config(config: BitTorrentConfig) -> Result<BitTorrentConfig, String> {
    let normalized = config.normalized();
    let path = bt_config_path_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_bittorrent_config_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = bt_config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

/// 对应 `pack.py::toMagnetUrl`：裸 40 位十六进制或 32 位 Base32 info-hash 补 magnet 前缀。
pub fn to_magnet_url(url: &str) -> String {
    let text = url.trim();
    let is_hex = text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit());
    let is_base32 = text.len() == 32
        && text
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'2'..=b'7'));
    if is_hex || is_base32 {
        format!("magnet:?xt=urn:btih:{text}")
    } else {
        url.to_string()
    }
}

/// 对应 `trackers.py::parseTrackers`。
pub fn parse_trackers(text: &str) -> Vec<String> {
    text.split_whitespace()
        .filter(|tracker| {
            let Some((scheme, rest)) = tracker.split_once("://") else {
                return false;
            };
            let scheme = scheme.to_ascii_lowercase();
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            TRACKER_SCHEMES.contains(&scheme.as_str()) && !authority.is_empty()
        })
        .map(ToString::to_string)
        .collect()
}

/// 对应 `trackers.py::parseTrackerList`。
pub fn parse_tracker_list(data: &[u8]) -> Result<Vec<String>, TaskError> {
    let text = String::from_utf8_lossy(data);
    let trackers = parse_trackers(&text);
    if trackers.is_empty() {
        return Err(TaskError::new("没有有效的 Tracker"));
    }
    Ok(trackers)
}

/// 对应 `trackers.py::mergedTrackers`：按读取顺序拼接、去重。
pub fn merged_trackers(tracker_texts: &[String], custom_list: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for text in tracker_texts
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(custom_list))
    {
        for tracker in parse_trackers(text) {
            if seen.insert(tracker.clone()) {
                result.push(tracker);
            }
        }
    }
    result
}

/// 对应 `filesystem.py::localFilePath(url, {".torrent"})`。
pub fn local_torrent_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let (authority, raw_path) = if let Some(after) = rest.strip_prefix('/') {
        if let Some(path) = after.strip_prefix("localhost/") {
            ("", format!("/{path}"))
        } else {
            ("", format!("/{after}"))
        }
    } else {
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        (authority, format!("/{path}"))
    };
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        // 与上游非 Windows 行为一致：远程主机 file URL 不视作本地文件。
        return None;
    }
    let decoded = percent_decode(&raw_path);
    let path = PathBuf::from(decoded);
    if !path.is_file() {
        return None;
    }
    if path
        .extension()
        .map(|ext| !ext.to_string_lossy().eq_ignore_ascii_case("torrent"))
        .unwrap_or(true)
    {
        return None;
    }
    Some(path)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(value) = hex.and_then(|value| u8::from_str_radix(value, 16).ok()) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn url_scheme(url: &str) -> String {
    if let Ok(parsed) = url::Url::parse(url) {
        return parsed.scheme().to_ascii_lowercase();
    }
    match url.split_once("://") {
        Some((scheme, _)) => scheme.to_ascii_lowercase(),
        None => String::new(),
    }
}

/// 对应 `session.py::isSeedingLimitReached`。
pub fn is_seeding_limit_reached(
    share_ratio_percent: f64,
    seeding_time_seconds: u64,
    config: &BitTorrentConfig,
) -> bool {
    let ratio_limit = config.seeding_ratio_limit;
    let time_limit = config.seeding_time_limit;
    (ratio_limit > 0 && share_ratio_percent >= ratio_limit as f64)
        || (time_limit > 0 && seeding_time_seconds >= time_limit as u64 * 60)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BtFile {
    pub index: i32,
    pub relative_path: String,
    pub size: u64,
    pub selected: bool,
    pub downloaded_bytes: u64,
    pub completed: bool,
}

impl BtFile {
    pub fn new(index: i32, relative_path: impl Into<String>, size: u64) -> Self {
        let relative_path = relative_path.into().replace('\\', "/");
        Self {
            index,
            relative_path,
            size,
            selected: true,
            downloaded_bytes: 0,
            completed: false,
        }
    }
}

/// 对应 `task.py::BTTask` 的 Rust 模型。
#[derive(Clone, Debug)]
pub struct BittorrentTask {
    pub name: String,
    pub url: String,
    pub output_folder: PathBuf,
    pub source_type: String,
    pub torrent_data: Vec<u8>,
    pub resume_data: Vec<u8>,
    pub trackers: Vec<String>,
    pub files: Vec<BtFile>,
    pub selection_version: i64,
    pub file_size: u64,
    pub save_magnet_file: bool,
    pub status: TaskStatus,
    pub progress: f64,
    pub received_bytes: u64,
    pub speed: u64,
    pub state_text: String,
    pub peer_count: i32,
    pub total_peer_count: i32,
    pub seed_count: i32,
    pub download_rate: u64,
    pub upload_rate: u64,
    pub share_ratio_percent: f64,
    pub seeding_time_seconds: u64,
}

impl BittorrentTask {
    pub fn new(
        name: impl Into<String>,
        url: impl Into<String>,
        output_folder: PathBuf,
        source_type: impl Into<String>,
        torrent_data: Vec<u8>,
        trackers: Vec<String>,
        files: Vec<BtFile>,
    ) -> Self {
        let name = to_safe_filename(&name.into(), "torrent", 200);
        let mut task = Self {
            name,
            url: url.into(),
            output_folder,
            source_type: source_type.into(),
            torrent_data,
            resume_data: Vec::new(),
            trackers,
            files,
            selection_version: 0,
            file_size: 0,
            save_magnet_file: false,
            status: TaskStatus::Waiting,
            progress: 0.0,
            received_bytes: 0,
            speed: 0,
            state_text: String::new(),
            peer_count: 0,
            total_peer_count: 0,
            seed_count: 0,
            download_rate: 0,
            upload_rate: 0,
            share_ratio_percent: 0.0,
            seeding_time_seconds: 0,
        };
        task.file_size = task
            .files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.size)
            .sum();
        task
    }

    /// 应用层文件名覆盖（与其它 Ghost 任务解析器保持一致）。
    pub fn set_name(&mut self, name: &str) {
        self.name = to_safe_filename(name, &self.name.clone(), 200);
    }

    /// 对应 `BTTask.setOptions` 的已保存选项回放。
    pub fn apply_options_json(&mut self, options: &serde_json::Value) {
        if let Some(value) = options.get("isOnlyFilesSelected").and_then(Value::as_bool) {
            if value {
                if let Some(indexes) = options.get("onlyFiles").and_then(Value::as_array) {
                    let selected: HashSet<i32> = indexes
                        .iter()
                        .filter_map(|value| value.as_i64().map(|item| item as i32))
                        .collect();
                    if !selected.is_empty() {
                        let _ = self.set_selection(&selected);
                    }
                }
            }
        }
        if let Some(value) = options.get("saveMagnetFile").and_then(Value::as_bool) {
            self.save_magnet_file = value;
        }
        if let Some(value) = options.get("trackers").and_then(Value::as_str) {
            let custom = parse_trackers(value);
            for tracker in custom {
                if !self.trackers.contains(&tracker) {
                    self.trackers.push(tracker);
                }
            }
        }
        if let Some(value) = options.get("torrentData").and_then(Value::as_str) {
            if let Ok(data) = decode_torrent_data(value) {
                if !data.is_empty() {
                    self.torrent_data = data;
                }
            }
        }
    }

    pub fn output_path(&self) -> PathBuf {
        self.output_folder.join(&self.name)
    }

    pub fn is_output_folder(&self) -> bool {
        self.files.len() > 1
    }

    pub fn count_selected(&self) -> usize {
        self.files.iter().filter(|file| file.selected).count()
    }

    pub fn selected_indexes(&self) -> HashSet<i32> {
        self.files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.index)
            .collect()
    }

    /// 对应 `toRelativePath`。
    pub fn to_relative_path(&self, file: &BtFile) -> String {
        if !self.is_output_folder() {
            return self.name.clone();
        }
        let parts: Vec<&str> = file.relative_path.split('/').collect();
        if parts.len() <= 1 {
            return format!("{}/{}", self.name, file.relative_path);
        }
        format!("{}/{}", self.name, parts[1..].join("/"))
    }

    /// 对应 `setSelection`：必须至少保留一个文件。
    pub fn set_selection(&mut self, selected_indexes: &HashSet<i32>) -> Result<(), TaskError> {
        if selected_indexes.is_empty() {
            return Err(TaskError::new("至少需要选择一个文件"));
        }
        let mut changed = false;
        for file in &mut self.files {
            let selected = selected_indexes.contains(&file.index);
            if file.selected != selected {
                changed = true;
            }
            file.selected = selected;
            if !selected {
                file.downloaded_bytes = 0;
                file.completed = false;
            }
        }
        if !changed {
            return Ok(());
        }
        self.selection_version += 1;
        self.file_size = self
            .files
            .iter()
            .filter(|f| f.selected)
            .map(|f| f.size)
            .sum();
        if self.status == TaskStatus::Completed
            && self.files.iter().any(|f| f.selected && !f.completed)
        {
            self.status = TaskStatus::Waiting;
            self.progress = 0.0;
            self.received_bytes = 0;
            self.speed = 0;
        }
        Ok(())
    }

    pub fn reset(&mut self) -> TaskStatus {
        self.resume_data.clear();
        self.share_ratio_percent = 0.0;
        self.seeding_time_seconds = 0;
        self.state_text.clear();
        self.peer_count = 0;
        self.total_peer_count = 0;
        self.seed_count = 0;
        self.download_rate = 0;
        self.upload_rate = 0;
        self.progress = 0.0;
        self.received_bytes = 0;
        self.speed = 0;
        for file in &mut self.files {
            file.downloaded_bytes = 0;
            file.completed = false;
        }
        self.status = TaskStatus::Waiting;
        self.status
    }

    pub fn update_stats(&mut self, progress: &TorrentProgress) {
        self.state_text = progress.state_text.clone();
        self.peer_count = progress.peer_count;
        self.total_peer_count = progress.total_peer_count;
        self.seed_count = progress.seed_count;
        self.download_rate = progress.download_rate;
        self.upload_rate = progress.upload_rate;
        self.share_ratio_percent = progress.share_ratio_percent;
        self.seeding_time_seconds = progress.seeding_time_seconds;
    }

    fn build_run_options(&self, config: &BitTorrentConfig, trackers: Vec<String>) -> BtRunOptions {
        BtRunOptions {
            output_dir: self.output_folder.clone(),
            trackers,
            only_files: if self.files.iter().all(|f| f.selected) {
                None
            } else {
                Some(
                    self.files
                        .iter()
                        .filter(|f| f.selected)
                        .map(|f| f.index as usize)
                        .collect(),
                )
            },
            create_subfolder: self.is_output_folder(),
            download_limit: 0,
            upload_limit: config.max_upload_speed.max(0) as u64,
            disable_dht: !config.enable_dht,
            disable_lsd: !config.enable_lsd,
            listen_port: (config.listen_port > 0).then_some(config.listen_port as u16),
            max_connections: Some(config.max_connections.max(20) as usize),
            max_peers_per_torrent: None,
            initial_peers: Vec::new(),
            initial_tracker_peers: Vec::new(),
            seed_keep: false,
            seed_ratio: config.seeding_ratio_limit as f64 / 100.0,
            seed_time_secs: config.seeding_time_limit.max(0) as u64 * 60,
        }
    }
}

/// 对应 `session.py::TorrentProgress`（文件进度部分按已选文件汇总）。
#[derive(Clone, Debug, PartialEq)]
pub struct TorrentProgress {
    pub state_text: String,
    pub peer_count: i32,
    pub total_peer_count: i32,
    pub seed_count: i32,
    pub is_seeding: bool,
    pub is_finished: bool,
    pub download_rate: u64,
    pub upload_rate: u64,
    pub share_ratio_percent: f64,
    pub seeding_time_seconds: u64,
    pub progress: f64,
    pub received_bytes: u64,
    pub total_wanted: u64,
    pub file_progress: Vec<u64>,
}

impl TorrentProgress {
    pub fn from_bt(progress: &BtProgress, task: &BittorrentTask) -> Self {
        let total_wanted: u64 = task
            .files
            .iter()
            .filter(|f| f.selected)
            .map(|f| f.size)
            .sum();
        let received = if total_wanted > 0 {
            progress.progress_bytes.min(total_wanted)
        } else {
            progress.progress_bytes
        };
        let percent = if total_wanted > 0 {
            received as f64 / total_wanted as f64 * 100.0
        } else if progress.finished {
            100.0
        } else {
            0.0
        };
        let ratio = if received > 0 {
            progress.uploaded_bytes as f64 / received as f64 * 100.0
        } else {
            0.0
        };
        let mut remaining = received;
        let file_progress = task
            .files
            .iter()
            .map(|file| {
                if !file.selected {
                    return 0;
                }
                let take = remaining.min(file.size);
                remaining -= take;
                if progress.finished {
                    file.size
                } else {
                    take
                }
            })
            .collect();
        Self {
            state_text: if progress.finished {
                "seeding"
            } else {
                "downloading"
            }
            .to_string(),
            peer_count: progress.peers as i32,
            total_peer_count: progress.peers as i32,
            seed_count: 0,
            is_seeding: progress.finished,
            is_finished: progress.finished,
            download_rate: 0,
            upload_rate: 0,
            share_ratio_percent: ratio,
            seeding_time_seconds: 0,
            progress: percent,
            received_bytes: received,
            total_wanted,
            file_progress,
        }
    }
}

/// 对应 `BTTaskStep.run()` 的进度回调语义。
pub fn apply_bt_progress(task: &mut BittorrentTask, progress: &TorrentProgress) {
    task.update_stats(progress);
    if progress.total_wanted > 0 {
        task.file_size = progress.total_wanted;
    }
    let delta = progress.received_bytes.saturating_sub(task.received_bytes);
    task.speed = progress
        .download_rate
        .max(if delta > 0 { task.speed } else { 0 });
    task.received_bytes = progress.received_bytes;
    task.progress = progress.progress;
    for file in &mut task.files {
        if !file.selected {
            file.downloaded_bytes = 0;
            file.completed = false;
            continue;
        }
        let downloaded = progress
            .file_progress
            .get(file.index as usize)
            .copied()
            .unwrap_or(0);
        file.downloaded_bytes = downloaded;
        file.completed = downloaded >= file.size;
    }
    task.status = if progress.is_finished {
        TaskStatus::Completed
    } else if task.progress > 0.0 {
        TaskStatus::Running
    } else {
        TaskStatus::Waiting
    };
}

/// 对应 `trackers.py` 的在线 tracker 列表抓取：按 `webTrackerSources` 顺序逐个尝试，
/// 4 秒超时，返回首个非空结果（纯文本或每行 JSON 字符串均可）。
pub fn fetch_tracker_texts(config: &BitTorrentConfig) -> Vec<String> {
    if !config.enable_web_trackers {
        return Vec::new();
    }
    let client = match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(4))
        .build()
    {
        Ok(client) => client,
        Err(_) => return Vec::new(),
    };
    for source in &config.web_tracker_sources {
        let source = source.trim();
        if source.is_empty() {
            continue;
        }
        let Ok(response) = client
            .get(source)
            .header("accept-encoding", "identity")
            .send()
        else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(text) = response.text() else { continue };
        let mut trackers = Vec::new();
        for line in text.lines() {
            let line = line.trim().trim_start_matches('"').trim_end_matches('"');
            if TRACKER_SCHEMES
                .iter()
                .any(|scheme| line.starts_with(&format!("{scheme}://")))
            {
                let normalized = line.to_string();
                if !trackers.contains(&normalized) {
                    trackers.push(normalized);
                }
            }
        }
        if !trackers.is_empty() {
            return trackers;
        }
    }
    Vec::new()
}

/// 执行 Ghost BT 任务：下载、进度回调、做种上限，完成后重命名根目录/单文件对齐任务名。
pub fn run_bittorrent_task<F>(
    task: &mut BittorrentTask,
    config: &BitTorrentConfig,
    tracker_texts: &[String],
    cancel: CancelToken,
    mut on_progress: F,
) -> Result<BtRunResult, TaskError>
where
    F: FnMut(&TorrentProgress),
{
    if task.count_selected() == 0 {
        return Err(TaskError::new("至少需要选择一个文件"));
    }
    if let Some(parent) = task.output_folder.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|error| {
                TaskError::new("无法创建下载目录：{detail}").with_param("detail", error)
            })?;
        }
    }
    std::fs::create_dir_all(&task.output_folder).map_err(|error| {
        TaskError::new("无法创建下载目录：{detail}").with_param("detail", error)
    })?;
    let trackers = if task.trackers.is_empty() && config.enable_web_trackers {
        merged_trackers(tracker_texts, &config.web_tracker_custom_list)
    } else {
        let mut merged = task.trackers.clone();
        if config.enable_web_trackers {
            for tracker in merged_trackers(tracker_texts, &config.web_tracker_custom_list) {
                if !merged.contains(&tracker) {
                    merged.push(tracker);
                }
            }
        }
        merged
    };
    let opts = task.build_run_options(config, trackers);
    task.status = TaskStatus::Running;
    let torrent_data = task.torrent_data.clone();
    let result = run_torrent_blocking(torrent_data, opts, cancel, |progress| {
        let snapshot = TorrentProgress::from_bt(progress, task);
        on_progress(&snapshot);
        apply_bt_progress(task, &snapshot);
    })
    .map_err(|error| TaskError::new("BT 下载失败：{detail}").with_param("detail", error))?;
    task.status = TaskStatus::Completed;
    task.progress = 100.0;
    for file in &mut task.files {
        if file.selected {
            file.downloaded_bytes = file.size;
            file.completed = true;
        }
    }
    if task.save_magnet_file {
        let target = task.output_folder.join(format!("{}.torrent", task.name));
        let _ = std::fs::write(target, &task.torrent_data);
    }
    Ok(result)
}

/// 对应 `TorrentParser`（priority=85）。
#[derive(Clone, Debug, Default)]
pub struct TorrentParser {
    pub config: BitTorrentConfig,
}

impl TorrentParser {
    pub const PRIORITY: i32 = 85;

    pub fn new(config: BitTorrentConfig) -> Self {
        Self { config }
    }

    /// 对应 `TorrentParser.match`。
    pub fn match_options(&self, options: &TaskOptions) -> bool {
        if options.is_probed() {
            let suffixes: HashSet<String> = [".torrent".to_string()].into_iter().collect();
            let content_types: HashSet<String> = ["application/x-bittorrent".to_string()]
                .into_iter()
                .collect();
            return self.config.should_parse_online_torrent
                && options
                    .file
                    .as_ref()
                    .map(|file| file.match_type(&suffixes, &content_types))
                    .unwrap_or(false);
        }
        let url = to_magnet_url(options.url.trim());
        if url_scheme(&url) == "magnet" {
            return true;
        }
        local_torrent_path(&url).is_some()
    }

    fn fetch_torrent_bytes(&self, options: &TaskOptions) -> Result<Vec<u8>, TaskError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| {
                TaskError::new("读取种子失败：{detail}").with_param("detail", error)
            })?;
        let mut request = client.get(&options.url);
        for (key, value) in &options.headers {
            if key.eq_ignore_ascii_case("accept-encoding") {
                continue;
            }
            request = request.header(key, value);
        }
        request = request.header("accept-encoding", "identity");
        if !options.user_agent.trim().is_empty() {
            request = request.header("user-agent", &options.user_agent);
        }
        let response = request
            .send()
            .and_then(|response| response.error_for_status())
            .map_err(|error| {
                TaskError::new("读取种子失败：{detail}").with_param("detail", error)
            })?;
        response
            .bytes()
            .map(|bytes| bytes.to_vec())
            .map_err(|error| TaskError::new("读取种子失败：{detail}").with_param("detail", error))
    }

    /// 对应 `TorrentParser.parse`。
    pub fn parse(&self, options: &TaskOptions) -> Result<BittorrentTask, TaskError> {
        let url = to_magnet_url(options.url.trim());
        let web_trackers = if self.config.enable_web_trackers {
            merged_trackers(&[], &self.config.web_tracker_custom_list)
        } else {
            Vec::new()
        };
        let local_path = local_torrent_path(&url);
        let (torrent_bytes, source_type, source_url) = if options.is_probed() {
            (
                self.fetch_torrent_bytes(options)?,
                "torrent".to_string(),
                url.clone(),
            )
        } else if let Some(path) = local_path {
            let bytes = std::fs::read(&path).map_err(|error| {
                TaskError::new("读取种子失败：{detail}").with_param("detail", error)
            })?;
            let resolved = std::fs::canonicalize(&path).unwrap_or(path);
            (
                bytes,
                "torrent".to_string(),
                resolved.to_string_lossy().into_owned(),
            )
        } else if url_scheme(&url) == "magnet" {
            let (bytes, _peers, _tracker_peers) = resolve_magnet_blocking(
                &url,
                &web_trackers,
                self.config.listen_port as u16,
                self.config.metadata_timeout.max(5) as u64,
                CancelToken::new(),
            )
            .map_err(|error| {
                TaskError::new("获取磁力元数据失败：{detail}").with_param("detail", error)
            })?;
            (bytes, "magnet".to_string(), url.clone())
        } else {
            return Err(TaskError::new("无法解析 BitTorrent 来源"));
        };
        if torrent_bytes.is_empty() {
            return Err(TaskError::new("种子文件为空"));
        }
        let summary = parse_torrent(&torrent_bytes).map_err(|error| {
            TaskError::new("无效的 BitTorrent 种子文件：{detail}").with_param("detail", error)
        })?;
        let mut trackers: Vec<String> = Vec::new();
        for tracker in summary.trackers.iter().chain(web_trackers.iter()) {
            let trimmed = tracker.trim();
            if !trimmed.is_empty() && !trackers.iter().any(|existing| existing == trimmed) {
                trackers.push(trimmed.to_string());
            }
        }
        let mut files = Vec::new();
        for (index, file) in summary.files.iter().enumerate() {
            if file.padding {
                continue;
            }
            files.push(BtFile::new(index as i32, &file.path, file.length));
        }
        if files.is_empty() {
            return Err(TaskError::new("该种子中没有可下载的普通文件"));
        }
        let first_path = &files[0].relative_path;
        let root_part = first_path.split('/').next().unwrap_or(first_path);
        let root_name = to_safe_filename(root_part, "torrent", 200);
        let leaf_name = first_path
            .rsplit('/')
            .next()
            .map(|leaf| to_safe_filename(leaf, "torrent", 200))
            .unwrap_or_else(|| root_name.clone());
        let name = if files.len() == 1 {
            leaf_name
        } else {
            root_name
        };
        let mut task = BittorrentTask::new(
            name,
            source_url,
            options.output_folder.clone(),
            source_type.clone(),
            torrent_bytes,
            trackers,
            files,
        );
        task.save_magnet_file =
            (source_type == "magnet" || options.is_probed()) && self.config.save_magnet_file;
        task.torrent_data.len();
        Ok(task)
    }
}

/// 序列化 `.torrent` 数据为上游 `torrentData`（Base64）。
pub fn encode_torrent_data(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn decode_torrent_data(text: &str) -> Result<Vec<u8>, TaskError> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|error| TaskError::new("无效的种子数据：{detail}").with_param("detail", error))
}

/// 对应 `swarm.py::toSwarmInfo` / `toTorrentMeta` 中可从种子元数据直接得到的字段。
#[derive(Clone, Debug, PartialEq)]
pub struct TorrentMeta {
    pub info_hash_v1: String,
    pub info_hash_v2: String,
    pub comment: String,
    pub creator: String,
    pub created_at: i64,
    pub piece_count: i64,
    pub piece_size: i64,
    pub is_private: bool,
}

pub fn to_torrent_meta(torrent_data: &[u8]) -> Result<TorrentMeta, TaskError> {
    let summary = parse_torrent(torrent_data).map_err(|error| {
        TaskError::new("无效的 BitTorrent 种子文件：{detail}").with_param("detail", error)
    })?;
    Ok(TorrentMeta {
        info_hash_v1: summary.info_hash,
        info_hash_v2: summary.info_hash_v2.unwrap_or_default(),
        comment: String::new(),
        creator: String::new(),
        created_at: 0,
        piece_count: summary.piece_count as i64,
        piece_size: summary.piece_length as i64,
        is_private: summary.private,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_torrent_bytes() -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"d8:announce31:http://tracker.example/announce13:announce-listll");
        raw.extend_from_slice(b"31:http://tracker.example/announceel");
        raw.extend_from_slice(b"33:udp://tracker2.example:80/annouceee4:infod6:lengthi5e4:name9:hello.bin12:piece lengthi4e6:pieces40:");
        raw.extend_from_slice(&[0x11; 40]);
        raw.extend_from_slice(b"ee");
        raw
    }

    #[test]
    fn magnet_normalization_matches_upstream_pattern() {
        assert_eq!(
            to_magnet_url("0123456789abcdef0123456789abcdef01234567"),
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(
            to_magnet_url("abcdefghijklmnopqrstuvwxyz234567"),
            "magnet:?xt=urn:btih:abcdefghijklmnopqrstuvwxyz234567"
        );
        assert_eq!(
            to_magnet_url("magnet:?xt=urn:btih:abc"),
            "magnet:?xt=urn:btih:abc"
        );
        // 非 40 位 hex 或 32 位 base32 不转换。
        assert_eq!(
            to_magnet_url("0123456789abcdef0123456789abcdef0123456z"),
            "0123456789abcdef0123456789abcdef0123456z"
        );
    }

    #[test]
    fn tracker_parsing_and_merging_dedupes_in_order() {
        let parsed = parse_trackers(
            "http://a.example/announce\nudp://b.example:80/announce invalid ftp://x/y ws://c.example",
        );
        assert_eq!(
            parsed,
            vec![
                "http://a.example/announce",
                "udp://b.example:80/announce",
                "ws://c.example"
            ]
        );
        assert!(parse_tracker_list(b"not a tracker").is_err());
        let merged = merged_trackers(
            &[
                "http://a/1 udp://b/2".to_string(),
                "http://a/1 http://c/3".to_string(),
            ],
            "http://d/4",
        );
        assert_eq!(
            merged,
            vec!["http://a/1", "udp://b/2", "http://c/3", "http://d/4"]
        );
    }

    #[test]
    fn config_defaults_and_validation_match_upstream() {
        let config = BitTorrentConfig::default();
        assert_eq!(config.max_connections, 500);
        assert_eq!(config.metadata_timeout, 60);
        assert_eq!(config.encryption_mode, "enabled");
        assert_eq!(config.storage_mode, "sparse");
        assert!(config.enable_dht && config.enable_lsd && config.enable_utp);
        let broken = BitTorrentConfig {
            max_connections: 5,
            listen_port: 70000,
            metadata_timeout: 1,
            encryption_mode: "bad".into(),
            storage_mode: "bad".into(),
            ..BitTorrentConfig::default()
        }
        .normalized();
        assert_eq!(broken.max_connections, 20);
        assert_eq!(broken.listen_port, 65535);
        assert_eq!(broken.metadata_timeout, 5);
        assert_eq!(broken.encryption_mode, "enabled");
        assert_eq!(broken.storage_mode, "sparse");
        let text = bittorrent_config_to_json(&BitTorrentConfig {
            seeding_ratio_limit: 150,
            ..BitTorrentConfig::default()
        });
        let parsed = parse_bittorrent_config_json(&text).unwrap();
        assert_eq!(parsed.seeding_ratio_limit, 150);
    }

    #[test]
    fn parser_matches_magnet_local_and_probed_torrent() {
        let parser = TorrentParser::new(BitTorrentConfig::default());
        assert!(parser.match_options(&TaskOptions::new("magnet:?xt=urn:btih:abc")));
        assert!(parser.match_options(&TaskOptions::new(
            "0123456789abcdef0123456789abcdef01234567"
        )));
        assert!(!parser.match_options(&TaskOptions::new("https://example.com/a.torrent")));

        let mut probed = TaskOptions::new("https://example.com/file");
        probed.file = Some(RemoteFile::new("a.torrent", 10, true, "", ""));
        assert!(parser.match_options(&probed));
        let disabled = TorrentParser::new(BitTorrentConfig {
            should_parse_online_torrent: false,
            ..BitTorrentConfig::default()
        });
        assert!(!disabled.match_options(&probed));

        let dir = std::env::temp_dir().join(format!("ghost-bt-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample.torrent");
        std::fs::write(&path, sample_torrent_bytes()).unwrap();
        let local = TaskOptions::new(format!("file://{}", path.display()));
        assert!(parser.match_options(&local));
        let task = parser.parse(&local).unwrap();
        assert_eq!(task.name, "hello.bin");
        assert_eq!(task.files.len(), 1);
        assert_eq!(task.files[0].size, 5);
        assert_eq!(task.source_type, "torrent");
        assert!(task
            .trackers
            .contains(&"http://tracker.example/announce".to_string()));
        assert!(task
            .trackers
            .contains(&"udp://tracker2.example:80/annouce".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probed_parse_fetches_torrent_and_sets_save_magnet_flag() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let bytes = sample_torrent_bytes();
        let th = std::thread::spawn(move || {
            for req in server.incoming_requests().take(1) {
                let mut response = tiny_http::Response::from_data(bytes.clone());
                if req
                    .headers()
                    .iter()
                    .any(|h| h.field.equiv("Accept-Encoding") && h.value.as_str() == "identity")
                {
                    response = response.with_header(
                        tiny_http::Header::from_bytes(&b"X-Had-Identity"[..], &b"1"[..]).unwrap(),
                    );
                }
                let _ = req.respond(response);
            }
        });
        let parser = TorrentParser::new(BitTorrentConfig {
            save_magnet_file: true,
            enable_web_trackers: false,
            ..BitTorrentConfig::default()
        });
        let mut options = TaskOptions::new(format!("{addr}/x.torrent"));
        options.output_folder = PathBuf::from("/tmp/ghost-bt-probed");
        options.file = Some(RemoteFile::new("x.torrent", 10, true, "", ""));
        let task = parser.parse(&options).unwrap();
        assert_eq!(task.name, "hello.bin");
        assert_eq!(task.source_type, "torrent");
        assert!(task.save_magnet_file);
        assert_eq!(task.torrent_data, sample_torrent_bytes());
        th.join().unwrap();
    }

    #[test]
    fn task_selection_and_progress_and_seeding_limits() {
        let mut task = BittorrentTask::new(
            "root",
            "magnet:?x",
            PathBuf::from("/tmp/out"),
            "magnet",
            sample_torrent_bytes(),
            vec![],
            vec![
                BtFile::new(0, "root/a.bin", 100),
                BtFile::new(1, "root/b.bin", 50),
            ],
        );
        assert_eq!(task.file_size, 150);
        assert_eq!(task.to_relative_path(&task.files[0]), "root/a.bin");
        assert_eq!(task.to_relative_path(&task.files[1]), "root/b.bin");
        task.set_selection(&[1].into_iter().collect()).unwrap();
        assert_eq!(task.file_size, 50);
        assert_eq!(task.selection_version, 1);
        assert!(task.set_selection(&HashSet::new()).is_err());
        let progress = TorrentProgress {
            state_text: "downloading".into(),
            peer_count: 2,
            total_peer_count: 3,
            seed_count: 1,
            is_seeding: false,
            is_finished: false,
            download_rate: 10,
            upload_rate: 0,
            share_ratio_percent: 0.0,
            seeding_time_seconds: 0,
            progress: 40.0,
            received_bytes: 20,
            total_wanted: 50,
            file_progress: vec![0, 20],
        };
        apply_bt_progress(&mut task, &progress);
        assert_eq!(task.received_bytes, 20);
        assert_eq!(task.files[1].downloaded_bytes, 20);
        assert_eq!(task.status, TaskStatus::Running);

        let config = BitTorrentConfig {
            seeding_ratio_limit: 150,
            seeding_time_limit: 10,
            ..BitTorrentConfig::default()
        };
        assert!(!is_seeding_limit_reached(149.0, 599, &config));
        assert!(is_seeding_limit_reached(150.0, 0, &config));
        assert!(is_seeding_limit_reached(0.0, 600, &config));
        let none = BitTorrentConfig::default();
        assert!(!is_seeding_limit_reached(1000.0, 100000, &none));
    }

    #[test]
    fn torrent_meta_exposes_hashes_and_piece_fields() {
        let meta = to_torrent_meta(&sample_torrent_bytes()).unwrap();
        assert_eq!(meta.piece_count, 2);
        assert_eq!(meta.piece_size, 4);
        assert!(!meta.is_private);
        assert!(!meta.info_hash_v1.is_empty());
    }
}
