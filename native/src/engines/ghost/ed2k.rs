//! 逐行移植自 Ghost Downloader 3 `features/ed2k_pack/*`：
//! `config.py`、`lists.py`、`pack.py`、`task.py` 与 `session.py` 的任务/会话参数部分。
//!
//! 上游通过 Kelpie 可执行文件运行 eD2k/Kad 网络；Rust 侧复用仓库内已 vendored 的
//! `risuko-ed2k`（MIT）作为协议执行后端，保留 Ghost 的链接解析、服务器/KAD 列表解析、
//! 做种上限与任务状态语义。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::engines::risuko::mirror::CancelToken;
use crate::engines::risuko::p2p::{
    parse_ed2k, run_ed2k_blocking_with_progress, Ed2kProgress, Ed2kRunOptions,
};

use super::filesystem::to_safe_filename;
use super::task::{TaskError, TaskOptions, TaskStatus};

pub const PROXY_SCHEMES: &[&str] = &["http", "socks4", "socks4a", "socks5", "socks5h"];
pub const KELPIE_REPO: &str = "https://github.com/XiaoYouChR/Kelpie";
pub const DEFAULT_SERVER_LIST_SOURCES: &[&str] = &[
    "https://upd.emule-security.org/server.met",
    "https://shortypower.org/server.met",
    "http://www.gruk.org/server.met",
];
pub const DEFAULT_NODE_LIST_SOURCES: &[&str] = &["https://upd.emule-security.org/nodes.dat"];

/// 对应 `config.py::ED2kConfig` 的配置字段（camelCase JSON，缺省走默认）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Ed2kConfig {
    pub associate_uri_schemes: bool,
    pub install_folder: PathBuf,
    pub enable_kad: bool,
    pub enable_upnp: bool,
    pub listen_port: i64,
    pub upload_rate_limit: i64,
    pub server_list_sources: Vec<String>,
    pub node_list_sources: Vec<String>,
    pub should_refresh_lists: bool,
    pub seeding_ratio_limit: i64,
    pub seeding_time_limit: i64,
}

impl Default for Ed2kConfig {
    fn default() -> Self {
        Self {
            associate_uri_schemes: false,
            install_folder: PathBuf::from("kelpie"),
            enable_kad: true,
            enable_upnp: true,
            listen_port: 0,
            upload_rate_limit: 0,
            server_list_sources: DEFAULT_SERVER_LIST_SOURCES
                .iter()
                .map(|value| value.to_string())
                .collect(),
            node_list_sources: DEFAULT_NODE_LIST_SOURCES
                .iter()
                .map(|value| value.to_string())
                .collect(),
            should_refresh_lists: true,
            seeding_ratio_limit: 0,
            seeding_time_limit: 0,
        }
    }
}

impl Ed2kConfig {
    pub fn normalized(&self) -> Self {
        Self {
            associate_uri_schemes: self.associate_uri_schemes,
            install_folder: self.install_folder.clone(),
            enable_kad: self.enable_kad,
            enable_upnp: self.enable_upnp,
            listen_port: self.listen_port.clamp(0, 65_535),
            upload_rate_limit: self.upload_rate_limit.clamp(0, 1024 * 1024 * 100),
            server_list_sources: self.server_list_sources.clone(),
            node_list_sources: self.node_list_sources.clone(),
            should_refresh_lists: self.should_refresh_lists,
            seeding_ratio_limit: self.seeding_ratio_limit.clamp(0, 10_000),
            seeding_time_limit: self.seeding_time_limit.clamp(0, 43_200),
        }
    }
}

pub fn parse_ed2k_config_json(text: &str) -> Result<Ed2kConfig, serde_json::Error> {
    serde_json::from_str::<Ed2kConfig>(text).map(|config| config.normalized())
}

pub fn ed2k_config_to_json(config: &Ed2kConfig) -> String {
    serde_json::to_string(&config.normalized()).unwrap_or_else(|_| "{}".to_string())
}

pub fn read_ed2k_config_file(path: &Path) -> Ed2kConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_ed2k_config_json(&text).ok())
        .unwrap_or_default()
}

pub fn write_ed2k_config_file(path: &Path, config: &Ed2kConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, ed2k_config_to_json(config))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static ED2K_CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static ED2K_CONFIG: OnceLock<Mutex<Ed2kConfig>> = OnceLock::new();

fn ed2k_config_path_slot() -> &'static Mutex<Option<PathBuf>> {
    ED2K_CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn ed2k_config_slot() -> &'static Mutex<Ed2kConfig> {
    ED2K_CONFIG.get_or_init(|| Mutex::new(Ed2kConfig::default()))
}

pub fn set_ed2k_config_store_path(path: PathBuf) {
    let loaded = read_ed2k_config_file(&path);
    if let Ok(mut slot) = ed2k_config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = ed2k_config_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_ed2k_config() -> Ed2kConfig {
    ed2k_config_slot()
        .lock()
        .map(|value| value.clone().normalized())
        .unwrap_or_default()
}

pub fn update_ed2k_config(config: Ed2kConfig) -> Result<Ed2kConfig, String> {
    let normalized = config.normalized();
    let path = ed2k_config_path_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_ed2k_config_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = ed2k_config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

const TAG_SIZES: &[(u8, usize)] = &[
    (0x01, 16),
    (0x03, 4),
    (0x04, 4),
    (0x05, 1),
    (0x08, 2),
    (0x09, 1),
    (0x0B, 8),
];

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    data.get(offset..offset + 2)
        .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// 对应 `lists.py::parseServerList`：解析 ed2k `server.met`，返回每台服务器的 6 字节 ip+port。
pub fn parse_server_list(data: &[u8]) -> Result<Vec<[u8; 6]>, TaskError> {
    if data.len() < 5 || ![0xE0, 0x0E, 0x0F].contains(&data[0]) {
        return Err(TaskError::new("不是有效的 server.met"));
    }
    let count = read_u32_le(data, 1).ok_or_else(|| TaskError::new("server.met 不完整"))? as usize;
    let mut offset = 5usize;
    let mut endpoints = Vec::new();
    let incomplete = || TaskError::new("server.met 不完整");
    for _ in 0..count {
        let endpoint = data.get(offset..offset + 6).ok_or_else(incomplete)?;
        let mut bytes = [0u8; 6];
        bytes.copy_from_slice(endpoint);
        endpoints.push(bytes);
        let tag_count = read_u32_le(data, offset + 6).ok_or_else(incomplete)? as usize;
        offset += 10;
        for _ in 0..tag_count {
            let head = *data.get(offset).ok_or_else(incomplete)?;
            let tag_type = head & 0x7F;
            if head & 0x80 != 0 {
                offset += 2;
            } else {
                let name_len = read_u16_le(data, offset + 1).ok_or_else(incomplete)? as usize;
                offset += 3 + name_len;
            }
            if let Some((_, size)) = TAG_SIZES.iter().find(|(kind, _)| *kind == tag_type) {
                offset += size;
            } else if (0x11..=0x20).contains(&tag_type) {
                offset += (tag_type - 0x10) as usize;
            } else if tag_type == 0x02 || tag_type == 0x07 || tag_type == 0x0A {
                let (size, len_len) = match tag_type {
                    0x02 => (
                        read_u16_le(data, offset).ok_or_else(incomplete)? as usize,
                        2,
                    ),
                    0x07 => (
                        read_u32_le(data, offset).ok_or_else(incomplete)? as usize,
                        4,
                    ),
                    _ => (*data.get(offset).ok_or_else(incomplete)? as usize, 1),
                };
                offset += len_len + size;
            } else if tag_type == 0x06 {
                let bit_len = read_u16_le(data, offset).ok_or_else(incomplete)? as usize;
                offset += 3 + bit_len / 8;
            } else {
                return Err(TaskError::new(format!(
                    "server.met 中有未知的标签类型 {tag_type:#x}"
                )));
            }
            if offset > data.len() {
                return Err(incomplete());
            }
        }
    }
    if offset > data.len() {
        return Err(incomplete());
    }
    if endpoints.is_empty() {
        return Err(TaskError::new("server.met 中没有服务器"));
    }
    Ok(endpoints)
}

/// 对应 `lists.py::parseNodeList`：解析 KAD `nodes.dat`，返回每个节点 16 字节 contact。
pub fn parse_node_list(data: &[u8]) -> Result<Vec<[u8; 16]>, TaskError> {
    let read_count = |offset: usize| -> usize { read_u32_le(data, offset).unwrap_or(0) as usize };
    let mut header_size = 4usize;
    let mut contact_size = 25usize;
    let mut count = read_count(0);
    if count == 0 && data.len() >= 12 {
        let version = read_count(4);
        if version == 3 {
            header_size = 16;
            contact_size = if read_count(8) == 1 { 25 } else { 34 };
        } else {
            header_size = 12;
            contact_size = if version == 2 { 34 } else { 25 };
        }
        count = read_count(header_size - 4);
    }
    if count == 0 || data.len() < header_size + count * contact_size {
        return Err(TaskError::new("不是有效的 nodes.dat"));
    }
    let mut nodes = Vec::with_capacity(count);
    let mut offset = header_size;
    while offset < header_size + count * contact_size {
        let mut node = [0u8; 16];
        node.copy_from_slice(&data[offset..offset + 16]);
        nodes.push(node);
        offset += contact_size;
    }
    Ok(nodes)
}

/// 把 `server.met` 的 6 字节 endpoint 转成 `risuko-ed2k` 使用的 `ip:port` 文本。
pub fn server_endpoints(data: &[u8]) -> Result<Vec<String>, TaskError> {
    Ok(parse_server_list(data)?
        .into_iter()
        .map(|endpoint| {
            format!(
                "{}.{}.{}.{}:{}",
                endpoint[0],
                endpoint[1],
                endpoint[2],
                endpoint[3],
                u16::from_be_bytes([endpoint[4], endpoint[5]])
            )
        })
        .collect())
}

/// 读取缓存服务器列表（存在时）。上游列表由 `BootstrapList` 存于应用数据目录。
pub fn load_server_endpoints(path: &Path) -> Vec<String> {
    std::fs::read(path)
        .ok()
        .and_then(|data| server_endpoints(&data).ok())
        .unwrap_or_default()
}

/// 对应 `task.py::isSeedingLimitReached`。
/// 优先读本地缓存的 `server.met`，不存在时按 `serverListSources` 拉取首个成功结果并缓存。
pub fn load_or_fetch_server_endpoints(config: &Ed2kConfig, cache_dir: &Path) -> Vec<String> {
    let cache_path = cache_dir.join("ed2k").join("servers").join("server.met");
    let cached = load_server_endpoints(&cache_path);
    if !cached.is_empty() {
        return cached;
    }
    if !config.should_refresh_lists && config.server_list_sources.is_empty() {
        return Vec::new();
    }
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    {
        Ok(client) => client,
        Err(_) => return Vec::new(),
    };
    for source in &config.server_list_sources {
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
        let Ok(data) = response.bytes() else { continue };
        let data = data.to_vec();
        if let Ok(endpoints) = server_endpoints(&data) {
            if !endpoints.is_empty() {
                if let Some(parent) = cache_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&cache_path, &data);
                return endpoints;
            }
        }
    }
    Vec::new()
}

pub fn is_seeding_limit_reached(
    elapsed_seconds: u64,
    uploaded: u64,
    size: u64,
    config: &Ed2kConfig,
) -> bool {
    let ratio_limit = config.seeding_ratio_limit;
    if ratio_limit > 0 && size > 0 && uploaded.saturating_mul(100) >= ratio_limit as u64 * size {
        return true;
    }
    let time_limit = config.seeding_time_limit;
    time_limit > 0 && elapsed_seconds >= time_limit as u64 * 60
}

/// 对应 `task.py::ED2kTask`。
#[derive(Clone, Debug)]
pub struct Ed2kTask {
    pub name: String,
    pub url: String,
    pub file_size: u64,
    pub output_folder: PathBuf,
    pub uploaded_bytes: u64,
    pub seeding_time_seconds: u64,
    pub status: TaskStatus,
    pub progress: f64,
    pub received_bytes: u64,
    pub speed: u64,
}

impl Ed2kTask {
    pub fn new(
        name: impl Into<String>,
        url: impl Into<String>,
        file_size: u64,
        output_folder: PathBuf,
    ) -> Self {
        Self {
            name: to_safe_filename(&name.into(), "ed2k_download", 200),
            url: url.into(),
            file_size,
            output_folder,
            uploaded_bytes: 0,
            seeding_time_seconds: 0,
            status: TaskStatus::Waiting,
            progress: 0.0,
            received_bytes: 0,
            speed: 0,
        }
    }

    pub fn set_name(&mut self, name: &str) {
        self.name = to_safe_filename(name, &self.name.clone(), 200);
    }

    pub fn output_path(&self) -> PathBuf {
        self.output_folder.join(&self.name)
    }

    pub fn share_ratio_percent(&self) -> f64 {
        if self.file_size > 0 {
            self.uploaded_bytes as f64 / self.file_size as f64 * 100.0
        } else {
            0.0
        }
    }

    pub fn reset(&mut self) -> TaskStatus {
        self.uploaded_bytes = 0;
        self.seeding_time_seconds = 0;
        self.progress = 0.0;
        self.received_bytes = 0;
        self.speed = 0;
        self.status = TaskStatus::Waiting;
        self.status
    }
}

/// 对应 `pack.py::ED2kParser`（priority=45）。
#[derive(Clone, Debug, Default)]
pub struct Ed2kParser;

impl Ed2kParser {
    pub const PRIORITY: i32 = 45;

    pub fn new() -> Self {
        Self
    }

    pub fn match_options(&self, options: &TaskOptions) -> bool {
        options
            .url
            .trim()
            .to_ascii_lowercase()
            .starts_with("ed2k://")
    }

    pub fn parse(&self, options: &TaskOptions) -> Result<Ed2kTask, TaskError> {
        let url = options.url.trim().to_string();
        let summary = parse_ed2k(&url).map_err(|error| {
            TaskError::new("无效的 eD2k 链接：{detail}").with_param("detail", error)
        })?;
        Ok(Ed2kTask::new(
            summary.file_name,
            url,
            summary.file_size,
            options.output_folder.clone(),
        ))
    }
}

/// 执行 eD2k 任务：复用 `risuko-ed2k` 阻塞下载，进度回调与取消语义与 Ghost `ED2kTaskStep` 对齐。
pub fn run_ed2k_task<F>(
    task: &mut Ed2kTask,
    config: &Ed2kConfig,
    servers: Vec<String>,
    cancel: CancelToken,
    mut on_progress: F,
) -> Result<PathBuf, TaskError>
where
    F: FnMut(&Ed2kTask) + Send,
{
    if let Err(error) = std::fs::create_dir_all(&task.output_folder) {
        return Err(TaskError::new("无法创建下载目录：{detail}").with_param("detail", error));
    }
    let progress = Arc::new(Ed2kProgress::default());
    let done = Arc::new(AtomicBool::new(false));
    task.status = TaskStatus::Running;
    let opts = Ed2kRunOptions {
        output_dir: task.output_folder.clone(),
        auto_rename: false,
        servers,
        client_port: config.listen_port.max(0) as u16,
        cancel,
        proxy: None,
    };
    let poll_progress = progress.clone();
    let poll_done = done.clone();
    let initial_task = task.clone();
    let result = thread::scope(|scope| {
        let mut on_progress = on_progress;
        let poll = scope.spawn(move || {
            let mut snapshot = initial_task;
            while !poll_done.load(Ordering::Relaxed) {
                let total = poll_progress.total.load(Ordering::Relaxed);
                let completed = poll_progress.completed.load(Ordering::Relaxed);
                let speed = poll_progress.speed.load(Ordering::Relaxed);
                snapshot.file_size = total.max(snapshot.file_size);
                snapshot.received_bytes = completed;
                snapshot.speed = speed;
                snapshot.progress = if snapshot.file_size > 0 {
                    (completed as f64 / snapshot.file_size as f64 * 100.0).min(99.9)
                } else {
                    0.0
                };
                snapshot.status = TaskStatus::Running;
                on_progress(&snapshot);
                thread::sleep(Duration::from_millis(100));
            }
        });
        let result = run_ed2k_blocking_with_progress(&task.url, opts, Some(progress.clone()));
        done.store(true, Ordering::Relaxed);
        let _ = poll.join();
        result
    });
    let path = result
        .map_err(|error| TaskError::new("eD2k 下载失败：{detail}").with_param("detail", error))?;
    task.file_size = task.file_size.max(progress.total.load(Ordering::Relaxed));
    task.received_bytes = progress.completed.load(Ordering::Relaxed);
    task.progress = 100.0;
    task.speed = 0;
    task.status = TaskStatus::Completed;
    let target = task.output_path();
    if path != target && path.exists() && !target.exists() {
        if let Err(error) = std::fs::rename(&path, &target) {
            return Err(TaskError::new("重命名下载文件失败：{detail}").with_param("detail", error));
        }
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_server_met() -> Vec<u8> {
        // eMule server.met: 头部 0xE0 + count=1；6 字节 endpoint；tagCount=1；
        // tag type 0x05（u32，无名字）后跟 4 字节值。
        let mut data = vec![0xE0];
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&[10, 0, 0, 1, 0x18, 0xE0]); // 10.0.0.1:6368
        data.extend_from_slice(&1u32.to_le_bytes());
        data.push(0x83);
        data.extend_from_slice(&123u32.to_le_bytes());
        data.push(0);
        data
    }

    fn sample_nodes_dat() -> Vec<u8> {
        // 旧版格式：count(4) + count * 25 字节 contact。
        let mut data = vec![2u8, 0, 0, 0];
        for i in 0..2u8 {
            let mut node = [0u8; 25];
            node[0] = i;
            data.extend_from_slice(&node);
        }
        data
    }

    #[test]
    fn config_defaults_and_validation_match_upstream() {
        let config = Ed2kConfig::default();
        assert!(config.enable_kad && config.enable_upnp);
        assert_eq!(config.listen_port, 0);
        assert_eq!(config.server_list_sources.len(), 3);
        assert_eq!(config.node_list_sources.len(), 1);
        let normalized = Ed2kConfig {
            listen_port: 99999,
            upload_rate_limit: -5,
            seeding_ratio_limit: 50000,
            seeding_time_limit: 999999,
            ..Ed2kConfig::default()
        }
        .normalized();
        assert_eq!(normalized.listen_port, 65535);
        assert_eq!(normalized.upload_rate_limit, 0);
        assert_eq!(normalized.seeding_ratio_limit, 10_000);
        assert_eq!(normalized.seeding_time_limit, 43_200);
        let parsed = parse_ed2k_config_json(&ed2k_config_to_json(&config)).unwrap();
        assert_eq!(parsed, config);
    }

    #[test]
    fn parser_matches_and_parses_ed2k_link() {
        let parser = Ed2kParser::new();
        let url = "ed2k://|file|test.bin|1234|0123456789ABCDEF0123456789ABCDEF|/";
        assert!(parser.match_options(&TaskOptions::new(url)));
        assert!(parser.match_options(&TaskOptions::new("  ED2K://|file|x|1|AA|/")));
        assert!(!parser.match_options(&TaskOptions::new("magnet:?x")));
        let task = parser.parse(&TaskOptions::new(url)).unwrap();
        assert_eq!(task.name, "test.bin");
        assert_eq!(task.file_size, 1234);
        assert_eq!(task.url, url);
        assert_eq!(task.output_path(), PathBuf::from(".").join("test.bin"));
        assert!(parser.parse(&TaskOptions::new("ed2k://|bad|")).is_err());
    }

    #[test]
    fn server_and_node_lists_parse_like_upstream() {
        let endpoints = parse_server_list(&sample_server_met()).unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0], [10, 0, 0, 1, 0x18, 0xE0]);
        assert_eq!(
            server_endpoints(&sample_server_met()).unwrap(),
            vec!["10.0.0.1:6368"]
        );
        assert!(parse_server_list(b"nope").is_err());
        assert!(parse_server_list(&[0xE0, 0, 0, 0, 0]).is_err());

        let nodes = parse_node_list(&sample_nodes_dat()).unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0][0], 0);
        assert_eq!(nodes[1][0], 1);
        assert!(parse_node_list(&[0, 0, 0, 0]).is_err());

        // v3 头部：count=0，version=3，contact size=1（25 字节）+ 实际数量在 offset 12。
        let mut v3 = vec![0u8; 16];
        v3[4..8].copy_from_slice(&3u32.to_le_bytes());
        v3[8..12].copy_from_slice(&1u32.to_le_bytes());
        v3[12..16].copy_from_slice(&1u32.to_le_bytes());
        v3.extend_from_slice(&[7u8; 25]);
        let parsed = parse_node_list(&v3).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0][0], 7);
    }

    #[test]
    fn seeding_limit_matches_upstream() {
        let config = Ed2kConfig {
            seeding_ratio_limit: 100,
            seeding_time_limit: 10,
            ..Ed2kConfig::default()
        };
        assert!(!is_seeding_limit_reached(599, 99, 100, &config));
        assert!(is_seeding_limit_reached(0, 100, 100, &config));
        assert!(is_seeding_limit_reached(600, 0, 100, &config));
        let none = Ed2kConfig::default();
        assert!(!is_seeding_limit_reached(99999, 99999, 100, &none));
    }

    #[test]
    fn task_ratio_reset_and_output_path() {
        let mut task = Ed2kTask::new(
            "demo.bin",
            "ed2k://|file|demo.bin|200|00|/",
            200,
            PathBuf::from("/tmp/ed2k"),
        );
        assert_eq!(task.output_path(), PathBuf::from("/tmp/ed2k/demo.bin"));
        task.uploaded_bytes = 100;
        assert_eq!(task.share_ratio_percent(), 50.0);
        task.status = TaskStatus::Completed;
        task.progress = 100.0;
        task.reset();
        assert_eq!(task.status, TaskStatus::Waiting);
        assert_eq!(task.uploaded_bytes, 0);
        assert_eq!(task.progress, 0.0);
    }
}
