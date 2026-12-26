//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/manager.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//!
//! 本文件承接 `manager.rs` 中与调度器/队列/会话/RPC 相关的部分：任务入队与并发上限、
//! Waiting/Paused/Scheduled 队列、启动与抢占、暂停/恢复/重启/删除/清理、定时启动、
//! 队列重排（`changePosition`/`moveTasks`）、`updateTask`/`changeOption`/全局选项、
//! `tell*` 状态视图、上传/下载统计、路由规则 CRUD 与预览、GID 解析、会话落盘与关机。
//!
//! 阻塞版适配：
//! - `tokio::sync::RwLock/Notify` → `std::sync::Mutex` + `Condvar` 通知；
//! - 上游 `spawn_*` 执行线程改为可注入的 `WorkerLauncher`（默认无 worker，只做排队；
//!   `lib.rs` Rust 执行层或测试可注入，调用 `complete_worker`/`update_worker_progress`）；
//! - P2P（BT/eD2K/ADC/GnuTella/G2）相关字段和引擎初始化为空实现，但任务添加/队列/RPC 视图保持不变；
//! - `tracing` → `eprintln!`，异步 I/O 仍通过阻塞调用完成。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::cookie_store::CookieStore;
use super::events::{EngineEvent, EventBroadcaster};
use super::filename::safe_filename;
use super::http;
use super::media;
use super::metalink;
use super::mirror::CancelToken;
use super::options::{json_bool, EngineOptions};
use super::routing::{resolve_routing, TaskRoutingRule};
use super::session::SessionManager;
use super::task::{
    generate_gid, now_ms, DownloadFile, DownloadTask, FileUri, RpcKeyMask, TaskKind, TaskPatch,
    TaskStatus, UpdateTaskOutcome, UsenetTaskData, UsenetTaskFile, UsenetTaskOptions,
    UsenetTaskSegment,
};
use super::usenet;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

const SHUTDOWN_WORKER_WAIT: Duration = Duration::from_secs(5);
const MAX_STOPPED_RESULTS: usize = 1000;
const GRACE_SECS: u64 = 300;

const UPDATE_RESTART_OPTION_KEYS: &[&str] = &[
    "split",
    "max-download-limit",
    "header",
    "all-proxy",
    "proxy",
    "no-proxy",
    "user-agent",
    "referer",
    "cookie",
    "max-connection-per-server",
    "min-split-size",
    "checksum",
    "ftp-user",
    "ftp-passwd",
    "sftp-private-key",
    "sftp-private-key-passphrase",
    super::saved_login::OPTION,
];

const STARTUP_ONLY_OPTIONS: &[&str] = &[
    "listen-port",
    "rpc-host",
    "rpc-port",
    "rpc-secret",
    "pbh-enable",
    "pbh-listen-port",
    "pbh-rpc-secret",
    "dht-listen-port",
    "ed2k-port",
    "ed2k-kad-port",
];

fn is_startup_only(key: &str) -> bool {
    STARTUP_ONLY_OPTIONS.contains(&key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UriKind {
    Magnet,
    M3u8,
    Ed2k,
    Ftp,
    Media,
    LegacyP2p(TaskKind),
    Http,
}

pub(crate) fn media_downloads_supported() -> bool {
    !cfg!(target_os = "android")
}

fn is_magnet_uri(uri: &str) -> bool {
    uri.trim().to_ascii_lowercase().starts_with("magnet:")
}

pub(crate) fn uri_kind(uri: &str, options: &Map<String, Value>) -> UriKind {
    let uri = uri.trim();
    if is_magnet_uri(uri) {
        UriKind::Magnet
    } else if super::m3u8::parser::is_m3u8_uri(uri) {
        UriKind::M3u8
    } else if uri.to_ascii_lowercase().starts_with("ed2k://") {
        UriKind::Ed2k
    } else if super::ftp::is_ftp_uri(uri) {
        UriKind::Ftp
    } else if media::is_media_uri(uri) || media::is_force_ytdlp(options) {
        UriKind::Media
    } else if uri.to_ascii_lowercase().starts_with("adc://")
        || uri.to_ascii_lowercase().starts_with("adcs://")
    {
        UriKind::LegacyP2p(TaskKind::Adc)
    } else if uri.to_ascii_lowercase().starts_with("gnutella://")
        || uri.to_ascii_lowercase().starts_with("gnutella2://")
    {
        UriKind::LegacyP2p(TaskKind::Gnutella)
    } else if uri.to_ascii_lowercase().starts_with("g2://") {
        UriKind::LegacyP2p(TaskKind::G2)
    } else {
        UriKind::Http
    }
}

fn is_supported_http_task_uri(uri: &str) -> bool {
    url::Url::parse(uri)
        .ok()
        .is_some_and(|parsed| matches!(parsed.scheme(), "http" | "https"))
}

fn is_thunder_uri(uri: &str) -> bool {
    let trimmed = uri.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return false;
    };
    trimmed[..scheme_end].eq_ignore_ascii_case("thunder")
}

fn decode_thunder_ampersands(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let entity = &rest[start..];
        let end = entity[1..].find(';').map(|i| i + 2);
        match end {
            Some(end) => {
                let raw = &entity[1..end - 1];
                let decoded = if raw.eq_ignore_ascii_case("amp") || raw == "#38" || raw == "#x26" {
                    Some('&')
                } else {
                    None
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                } else {
                    out.push_str(&entity[..end]);
                }
                rest = &entity[end..];
            }
            None => {
                out.push_str(entity);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode_thunder_uri(uri: &str) -> Option<String> {
    use base64::Engine as _;
    let trimmed = uri.trim();
    if !is_thunder_uri(trimmed) {
        return None;
    }
    let scheme_end = trimmed.find("://")?;
    let encoded: String = trimmed[scheme_end + 3..]
        .trim_end_matches([')', '.'])
        .chars()
        .map(|ch| match ch {
            '-' => '+',
            '_' => '/',
            _ => ch,
        })
        .collect();
    if encoded.is_empty()
        || !encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return None;
    }
    let mut padded = encoded.clone();
    let padding = (4 - (padded.len() % 4)) % 4;
    padded.extend(std::iter::repeat_n('=', padding));
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()?;
    let decoded = String::from_utf8(bytes).ok()?;
    let wrapped = decoded.strip_prefix("AA")?.strip_suffix("ZZ")?.trim();
    if wrapped.is_empty() {
        return None;
    }
    Some(decode_thunder_ampersands(wrapped))
}

fn decode_thunder_http_uris(uris: Vec<String>) -> Result<Vec<String>, String> {
    uris.into_iter()
        .map(|uri| match decode_thunder_uri(&uri) {
            Some(decoded) if decoded.contains(['\r', '\n']) => {
                Err("URIs must not contain line breaks".to_string())
            }
            Some(decoded)
                if is_magnet_uri(&decoded)
                    || url::Url::parse(&decoded)
                        .ok()
                        .is_some_and(|parsed| matches!(parsed.scheme(), "http" | "https")) =>
            {
                Ok(decoded)
            }
            Some(_) => Err("Unsupported Thunder URI payload".to_string()),
            None if is_thunder_uri(&uri) => Err("Invalid Thunder URI".to_string()),
            None => Ok(uri),
        })
        .collect()
}

fn extract_filename_from_uri(uris: &[String]) -> String {
    let Some(uri) = uris.first() else {
        return String::new();
    };
    if let Ok(parsed) = url::Url::parse(uri) {
        if let Some(segment) = parsed
            .path_segments()
            .and_then(|mut segs| segs.next_back())
            .filter(|s| !s.is_empty())
        {
            let decoded = percent_encoding::percent_decode_str(segment)
                .decode_utf8_lossy()
                .into_owned();
            if !decoded.is_empty() {
                return decoded;
            }
        }
        return String::new();
    }
    if let Some(start) = uri.find("://") {
        let after_scheme = &uri[start + 3..];
        if let Some(path_start) = after_scheme.find('/') {
            let path = &after_scheme[path_start..];
            if let Some(file_part) = path.split('/').next_back() {
                let file_name = file_part
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .split('#')
                    .next()
                    .unwrap_or("");
                if !file_name.is_empty() {
                    return file_name.to_string();
                }
            }
        }
    }
    String::new()
}

fn infer_m3u8_output_name(uri: &str) -> String {
    let path = uri.split('?').next().unwrap_or(uri);
    let path = path.split('#').next().unwrap_or(path);
    let name = path.rsplit('/').next().unwrap_or("download");
    if let Some(stem) = name
        .strip_suffix(".m3u8")
        .or_else(|| name.strip_suffix(".m3u"))
    {
        format!("{stem}.ts")
    } else if name.is_empty() {
        "download.ts".to_string()
    } else {
        format!("{name}.ts")
    }
}

fn header_contains_cookie(value: &Value) -> bool {
    let text = value.as_str().map(str::to_string).unwrap_or_else(|| {
        value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    });
    text.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("cookie"))
    })
}

fn picks_own_dir(options: &Map<String, Value>, _default_dir: &str) -> bool {
    options
        .get("dir")
        .and_then(Value::as_str)
        .is_some_and(|dir| !dir.trim().is_empty())
}

fn task_requests_pause(options: &Map<String, Value>) -> bool {
    options.get("pause").and_then(json_bool).unwrap_or(false)
}

fn strip_part_suffix(filename: &str) -> &str {
    filename
        .strip_suffix(".part")
        .filter(|stem| !stem.is_empty())
        .unwrap_or(filename)
}

fn refresh_persisted_file_paths(task: &mut DownloadTask) {
    let file_count = task.files.len();
    let task_dir = task.dir.clone();
    let task_out = task.out.clone();
    for file in &mut task.files {
        let current_name = Path::new(&file.path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let from_path = current_name
            .strip_suffix(".part")
            .unwrap_or(current_name.as_str());
        let display_out = if file_count == 1 && !task_out.is_empty() {
            task_out.strip_suffix(".part").unwrap_or(task_out.as_str())
        } else {
            from_path
        };
        if display_out.is_empty() {
            continue;
        }
        file.path = format!("{task_dir}/{display_out}");
    }
}

fn parse_select_file(value: &str, file_count: usize) -> Option<HashSet<usize>> {
    let mut out = HashSet::new();
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        if let Some((a, b)) = part.split_once('-') {
            let a: usize = a.trim().parse().ok()?;
            let b: usize = b.trim().parse().ok()?;
            if a == 0 || b < a || b > file_count {
                return None;
            }
            out.extend((a - 1)..=(b - 1));
        } else {
            let idx: usize = part.parse().ok()?;
            if idx == 0 || idx > file_count {
                return None;
            }
            out.insert(idx - 1);
        }
    }
    Some(out)
}

fn normalize_select_file(value: &Value, file_count: usize) -> Result<Option<String>, String> {
    let selection = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Null => String::new(),
        _ => return Ok(None),
    };
    if !selection.trim().is_empty() && parse_select_file(&selection, file_count).is_none() {
        return Err(format!("Invalid select-file value: {selection}"));
    }
    Ok(Some(selection))
}

fn apply_select_file(files: &mut [DownloadFile], options: &Map<String, Value>) {
    let raw = options
        .get("select-file")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let wanted = if raw.is_empty() {
        None
    } else {
        parse_select_file(raw, files.len())
    };
    for (i, f) in files.iter_mut().enumerate() {
        f.selected = wanted
            .as_ref()
            .is_none_or(|set| set.contains(&i))
            .to_string();
    }
}

fn unique_tracker_urls(tiers: &[Vec<String>]) -> Vec<String> {
    let mut seen = HashSet::new();
    tiers
        .iter()
        .flatten()
        .filter(|url| seen.insert(url.as_str()))
        .cloned()
        .collect()
}

fn split_tracker_list(raw: &str) -> Vec<String> {
    raw.split(['\n', '\r', ',', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

struct AppliedTaskPatch {
    path_changed: bool,
    uris_changed: bool,
    primary_uri_changed: bool,
    options_need_restart: bool,
    tracker_urls_to_add: Vec<String>,
}

fn apply_task_patch(
    task: &mut DownloadTask,
    normalized_uris: Option<Vec<String>>,
    normalized_dir: Option<String>,
    normalized_out: Option<String>,
    normalized_trackers: &[String],
    patch_options: Option<Map<String, Value>>,
) -> AppliedTaskPatch {
    let old_primary = task.uris.first().cloned().unwrap_or_default();
    let mut uris_changed = false;
    let mut primary_uri_changed = false;
    if let Some(uris) = normalized_uris {
        if uris != task.uris {
            uris_changed = true;
            primary_uri_changed = uris.first().cloned().unwrap_or_default() != old_primary;
            task.uris = uris.clone();
            task.mirror_progress.clear();
            if let Some(file) = task.files.first_mut() {
                file.uris = uris
                    .iter()
                    .enumerate()
                    .map(|(i, u)| FileUri {
                        uri: u.clone(),
                        status: if i == 0 {
                            "used".to_string()
                        } else {
                            "waiting".to_string()
                        },
                    })
                    .collect();
            } else if !uris.is_empty() {
                let display_out = task.out.strip_suffix(".part").unwrap_or(&task.out);
                let path = if !display_out.is_empty() {
                    format!("{}/{}", task.dir, display_out)
                } else {
                    uris.first().cloned().unwrap_or_default()
                };
                task.files.push(DownloadFile {
                    index: "1".into(),
                    path,
                    length: "0".into(),
                    completed_length: "0".into(),
                    selected: "true".into(),
                    uris: uris
                        .iter()
                        .enumerate()
                        .map(|(i, u)| FileUri {
                            uri: u.clone(),
                            status: if i == 0 {
                                "used".to_string()
                            } else {
                                "waiting".to_string()
                            },
                        })
                        .collect(),
                });
            }
        }
    }

    let mut path_changed = false;
    if let Some(dir) = normalized_dir {
        if dir != task.dir {
            path_changed = true;
            task.dir = dir;
        }
    }
    if let Some(out) = normalized_out {
        if out != task.out {
            path_changed = true;
            task.out = out;
        }
    }
    if path_changed {
        refresh_persisted_file_paths(task);
        task.options
            .insert("dir".into(), Value::String(task.dir.clone()));
        if !task.out.is_empty() {
            task.options
                .insert("out".into(), Value::String(task.out.clone()));
        }
    }

    let mut options_need_restart = false;
    if let Some(opts) = patch_options {
        for (k, v) in opts {
            if v.is_null() {
                if UPDATE_RESTART_OPTION_KEYS.contains(&k.as_str()) && task.options.contains_key(&k)
                {
                    options_need_restart = true;
                }
                task.options.remove(&k);
            } else {
                if UPDATE_RESTART_OPTION_KEYS.contains(&k.as_str()) {
                    let changed = task.options.get(&k) != Some(&v);
                    if changed {
                        options_need_restart = true;
                    }
                }
                if k == "dir" {
                    if let Some(s) = v.as_str() {
                        let s = s.trim();
                        if !s.is_empty() && s != task.dir {
                            path_changed = true;
                            task.dir = s.to_string();
                        }
                    }
                } else if k == "out" {
                    if let Some(s) = v.as_str() {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            let s = http::sanitize_filename(trimmed);
                            if !s.is_empty() && s != task.out {
                                path_changed = true;
                                task.out = s;
                            }
                        }
                    }
                }
                task.options.insert(k, v);
            }
        }
        if path_changed {
            refresh_persisted_file_paths(task);
        }
    }

    let mut tracker_urls_to_add = Vec::new();
    if !normalized_trackers.is_empty() {
        let mut existing: HashSet<String> = HashSet::new();
        for tier in &task.bt_announce_list {
            for url in tier {
                existing.insert(url.clone());
            }
        }
        if let Some(raw) = task.options.get("bt-tracker").and_then(|v| v.as_str()) {
            existing.extend(split_tracker_list(raw));
        }
        for url in normalized_trackers {
            if existing.insert(url.clone()) {
                tracker_urls_to_add.push(url.clone());
            }
        }
        if !tracker_urls_to_add.is_empty() {
            task.bt_announce_list.push(tracker_urls_to_add.clone());
            task.options.insert(
                "bt-tracker".into(),
                Value::String(unique_tracker_urls(&task.bt_announce_list).join("\n")),
            );
        }
    }

    AppliedTaskPatch {
        path_changed,
        uris_changed,
        primary_uri_changed,
        options_need_restart,
        tracker_urls_to_add,
    }
}

#[derive(Clone)]
pub(crate) struct ActiveDownload {
    pub(crate) cancel_token: CancelToken,
    pub(crate) epoch: u64,
    pub(crate) started_at: u64,
}

#[derive(Clone)]
pub(crate) struct WorkerCompletion {
    pub total_length: u64,
    pub completed_length: u64,
    pub files: Vec<DownloadFile>,
}

impl WorkerCompletion {
    pub(crate) fn from_task(task: &DownloadTask) -> Self {
        Self {
            total_length: task.total_length,
            completed_length: task.completed_length,
            files: task.files.clone(),
        }
    }
}

pub(crate) type WorkerLauncher =
    Arc<dyn Fn(TaskManager, DownloadTask, u64, CancelToken) + Send + Sync>;

struct Inner {
    config_dir: PathBuf,
    tasks: Mutex<Vec<DownloadTask>>,
    active_downloads: Mutex<HashMap<String, ActiveDownload>>,
    options: Mutex<EngineOptions>,
    events: EventBroadcaster,
    session: SessionManager,
    save_gate: Mutex<()>,
    shutting_down: AtomicBool,
    epoch_seq: AtomicU64,
    saved_rev: AtomicU64,
    rev: AtomicU64,
    changed: Condvar,
    cookie_store: Arc<CookieStore>,
}

/// Risuko 任务管理器（阻塞版）。
///
/// 没有注入 worker 时只负责入队、并发计数和 RPC 视图；注入 `WorkerLauncher` 后
/// `try_start_next` 会为每个可启动任务启动线程，worker 必须调用
/// `complete_worker`（成功/失败）或 `update_worker_progress` 回报状态。
#[derive(Clone)]
pub(crate) struct TaskManager {
    inner: Arc<Inner>,
    worker: Option<WorkerLauncher>,
}

impl TaskManager {
    pub(crate) fn new(
        config_dir: &Path,
        options: EngineOptions,
        events: EventBroadcaster,
    ) -> Result<Self, String> {
        let session = SessionManager::new(config_dir);
        let (mut tasks, clean_session) = session.load_with_clean_flag();
        // 上游去重 GID：重复 GID 的任务生成不冲突后缀，避免 RPC/GID 索引歧义。
        let mut seen: HashSet<String> = HashSet::new();
        let mut repaired = false;
        for task in &mut tasks {
            if !seen.insert(task.gid.clone()) {
                let base = task.gid.clone();
                let mut ordinal = 2usize;
                loop {
                    let candidate = format!("{base}-{ordinal}");
                    if seen.insert(candidate.clone()) {
                        task.gid = candidate;
                        repaired = true;
                        break;
                    }
                    ordinal += 1;
                }
            }
        }
        let inner = Arc::new(Inner {
            config_dir: config_dir.to_path_buf(),
            tasks: Mutex::new(tasks),
            active_downloads: Mutex::new(HashMap::new()),
            options: Mutex::new(options),
            events,
            session,
            save_gate: Mutex::new(()),
            shutting_down: AtomicBool::new(false),
            epoch_seq: AtomicU64::new(0),
            saved_rev: AtomicU64::new(if clean_session && !repaired {
                u64::MAX
            } else {
                0
            }),
            rev: AtomicU64::new(1),
            changed: Condvar::new(),
            cookie_store: Arc::new(CookieStore::new(config_dir)),
        });
        let manager = Self {
            inner,
            worker: None,
        };
        if !clean_session || repaired {
            let _ = manager.save_session();
        }
        Ok(manager)
    }

    pub(crate) fn with_worker(mut self, worker: WorkerLauncher) -> Self {
        self.worker = Some(worker);
        self
    }

    pub(crate) fn has_worker(&self) -> bool {
        self.worker.is_some()
    }

    pub(crate) fn config_dir(&self) -> &Path {
        &self.inner.config_dir
    }

    pub(crate) fn events(&self) -> EventBroadcaster {
        self.inner.events.clone()
    }

    pub(crate) fn cookie_store(&self) -> &Arc<CookieStore> {
        &self.inner.cookie_store
    }

    pub(crate) fn subscribe_events(&self) -> std::sync::mpsc::Receiver<EngineEvent> {
        self.inner.events.subscribe()
    }

    pub(crate) fn options(&self) -> EngineOptions {
        lock(&self.inner.options).clone()
    }

    pub(crate) fn global_options(&self) -> Map<String, Value> {
        lock(&self.inner.options).global.clone()
    }

    fn bump_rev(&self) {
        self.inner.rev.fetch_add(1, Ordering::Release);
        self.inner.changed.notify_all();
    }

    pub(crate) fn wait_for_task_mutation(&self, timeout: Duration) -> bool {
        let guard = lock(&self.inner.tasks);
        let _ = self.inner.changed.wait_timeout(guard, timeout);
        true
    }

    fn enqueue(&self, mut task: DownloadTask) -> Result<String, String> {
        if task.gid.is_empty() {
            task.gid = generate_gid();
        }
        let gid = task.gid.clone();
        let pause = task_requests_pause(&task.options);
        let now = now_secs();
        let scheduled = task
            .options
            .get("risuko-start-at")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .filter(|&ts| ts > now);
        if let Some(ts) = scheduled {
            task.start_at = Some(ts);
            task.status = TaskStatus::Scheduled;
        } else if pause {
            task.status = TaskStatus::Paused;
        }
        {
            let mut tasks = lock(&self.inner.tasks);
            if tasks.iter().any(|t| t.gid == gid) {
                return Err(format!("GID {gid} already exists"));
            }
            tasks.push(task);
        }
        self.bump_rev();
        self.request_save();
        if scheduled.is_none() && !pause {
            self.try_start_next();
        }
        Ok(gid)
    }

    fn resolve_routing_for_task(
        &self,
        options: &Map<String, Value>,
        filename_hint: &str,
    ) -> (String, Option<String>) {
        let opts = self.options();
        let merged = opts.merge_task_options(options);
        let raw_dir = merged
            .get("dir")
            .and_then(Value::as_str)
            .unwrap_or(".")
            .to_string();
        let picked = picks_own_dir(options, &opts.dir());
        let decision = resolve_routing(
            &opts.task_routing_rules(),
            filename_hint,
            &raw_dir,
            &opts.file_category_dirs(),
        );
        if picked {
            return (raw_dir, decision.tag);
        }
        (decision.dir, decision.tag)
    }

    pub(crate) fn add_http_task(
        &self,
        uris: Vec<String>,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        let uris = decode_thunder_http_uris(uris)?;
        if let Some(magnet) = uris.iter().find(|u| is_magnet_uri(u)) {
            return self.add_magnet_task(magnet, options);
        }
        if uris.is_empty() {
            return Err("URI required".to_string());
        }
        if let Some(bad) = uris
            .iter()
            .find(|uri| !is_supported_http_task_uri(uri) && !super::ftp::is_ftp_uri(uri))
        {
            return Err(format!("Unsupported URI scheme: {bad}"));
        }
        let gid = generate_gid();
        let out_hint = options
            .get("out")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| extract_filename_from_uri(&uris));
        let (dir, tag) = self.resolve_routing_for_task(&options, strip_part_suffix(&out_hint));
        self.enqueue(DownloadTask::new_http(gid, uris, dir, tag, options))
    }

    pub(crate) fn add_media_task(
        &self,
        uri: &str,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        if !media_downloads_supported() {
            return Err("task.media-unsupported-android".to_string());
        }
        let gid = generate_gid();
        let out = options
            .get("out")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let (dir, tag) = self.resolve_routing_for_task(&options, strip_part_suffix(&out));
        self.enqueue(DownloadTask::new_media(
            gid,
            uri.to_string(),
            dir,
            tag,
            options,
        ))
    }

    pub(crate) fn add_m3u8_task(
        &self,
        uri: &str,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        let gid = generate_gid();
        let out = options
            .get("out")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| infer_m3u8_output_name(uri));
        let (dir, tag) = self.resolve_routing_for_task(&options, &out);
        self.enqueue(DownloadTask::new_simple_protocol(
            gid,
            TaskKind::M3u8,
            uri.to_string(),
            out,
            0,
            dir,
            tag,
            options,
        ))
    }

    pub(crate) fn add_ftp_task(
        &self,
        uri: &str,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        let gid = generate_gid();
        let out = options
            .get("out")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let filename_hint = if out.is_empty() {
            extract_filename_from_uri(&[uri.to_string()])
        } else {
            out
        };
        let (dir, tag) = self.resolve_routing_for_task(&options, strip_part_suffix(&filename_hint));
        self.enqueue(DownloadTask::new_ftp(
            gid,
            uri.to_string(),
            dir,
            tag,
            options,
        ))
    }

    pub(crate) fn add_metalink_task(
        &self,
        meta4: Vec<u8>,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        let xml = String::from_utf8(meta4).map_err(|e| format!("metalink is not UTF-8: {e}"))?;
        let files = metalink::parse(&xml)?;
        let gid = generate_gid();
        let filename_hint = files.first().map(|f| f.name.clone()).unwrap_or_default();
        let (dir, tag) = self.resolve_routing_for_task(&options, &filename_hint);
        let mut download_files = Vec::with_capacity(files.len());
        let mut checksums = Vec::with_capacity(files.len());
        for (i, f) in files.iter().enumerate() {
            download_files.push(DownloadFile {
                index: (i + 1).to_string(),
                path: format!("{dir}/{}", f.name),
                length: "0".to_string(),
                completed_length: "0".to_string(),
                selected: "true".to_string(),
                uris: f
                    .uris
                    .iter()
                    .map(|u| FileUri {
                        uri: u.clone(),
                        status: "waiting".to_string(),
                    })
                    .collect(),
            });
            checksums.push(Value::String(
                f.checksum
                    .as_ref()
                    .map(|c| format!("{}:{}", c.algo.name(), c.hex))
                    .unwrap_or_default(),
            ));
        }
        let mut options = options;
        apply_select_file(&mut download_files, &options);
        options.insert("metalink-checksums".to_string(), Value::Array(checksums));
        self.enqueue(DownloadTask::new_metalink(
            gid,
            dir,
            tag,
            options,
            download_files,
        ))
    }

    pub(crate) fn add_nzb_task(
        &self,
        nzb: Vec<u8>,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        let document = usenet::parse(&nzb)?;
        let filename_hint = document
            .title
            .clone()
            .or_else(|| document.files.first().map(|file| file.name.clone()))
            .unwrap_or_else(|| "usenet".to_string());
        let (dir, tag) = self.resolve_routing_for_task(&options, &filename_hint);
        let files: Vec<DownloadFile> = document
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let length = file
                    .segments
                    .iter()
                    .try_fold(0u64, |total, segment| total.checked_add(segment.bytes))
                    .ok_or_else(|| format!("NZB file {:?} byte count overflowed", file.name))?;
                Ok(DownloadFile {
                    index: (index + 1).to_string(),
                    path: Path::new(&dir)
                        .join(safe_filename(&file.name, "download"))
                        .to_string_lossy()
                        .to_string(),
                    length: length.to_string(),
                    completed_length: "0".to_string(),
                    selected: "true".to_string(),
                    uris: Vec::new(),
                })
            })
            .collect::<Result<_, String>>()?;
        let gid = generate_gid();
        let mut options = options;
        for key in [
            "username",
            "password",
            "usenet-username",
            "usenet-password",
            "archive-password",
            "usenet-archive-password",
        ] {
            options.remove(key);
        }
        options.insert(
            "usenet-nzb-bytes".to_string(),
            Value::Number((nzb.len() as u64).into()),
        );
        options.insert(
            "usenet-title".to_string(),
            document
                .title
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        options.insert(
            "usenet-segment-count".to_string(),
            Value::Number(
                document
                    .files
                    .iter()
                    .map(|file| file.segments.len() as u64)
                    .sum::<u64>()
                    .into(),
            ),
        );
        let usenet_options = UsenetTaskOptions {
            profile_id: options
                .get("usenet-profile-id")
                .and_then(Value::as_str)
                .map(str::to_string),
            cleanup_mode: options
                .get("usenet-cleanup-mode")
                .and_then(Value::as_str)
                .map(str::to_string),
            archive_limits: options.get("usenet-archive-limits").cloned(),
        };
        let metadata = UsenetTaskData {
            options: usenet_options,
            files: document
                .files
                .iter()
                .map(|file| UsenetTaskFile {
                    name: file.name.clone(),
                    subject: file.subject.clone(),
                    groups: file.groups.clone(),
                    segments: file
                        .segments
                        .iter()
                        .map(|segment| UsenetTaskSegment {
                            number: segment.number,
                            bytes: segment.bytes,
                            message_id: segment.message_id.clone(),
                        })
                        .collect(),
                })
                .collect(),
        };
        let names: Vec<String> = document
            .files
            .iter()
            .map(|file| safe_filename(&file.name, "download"))
            .collect();
        let deferred = usenet::deferred_par2_volumes(&names);
        let initial_bytes = metadata
            .files
            .iter()
            .enumerate()
            .filter(|(index, _)| !deferred.contains(index))
            .flat_map(|(_, file)| file.segments.iter())
            .fold(0u64, |sum, segment| sum.saturating_add(segment.bytes));
        let mut task = DownloadTask::new_usenet(gid, dir, tag, document.title, options, files)
            .with_usenet_data(metadata);
        task.total_length = initial_bytes;
        self.enqueue(task)
    }

    pub(crate) fn add_magnet_task(
        &self,
        uri: &str,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        let gid = generate_gid();
        let out = options
            .get("out")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let (dir, tag) = self.resolve_routing_for_task(&options, &out);
        let mut task = DownloadTask::new_torrent(gid, dir, tag, options);
        task.uris = vec![uri.to_string()];
        self.enqueue(task)
    }

    pub(crate) fn add_torrent_task(
        &self,
        torrent_data: Vec<u8>,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        use base64::Engine as _;
        let gid = generate_gid();
        let out = options
            .get("out")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let (dir, tag) = self.resolve_routing_for_task(&options, &out);
        let mut options = options;
        options.insert(
            "risuko-torrent-bytes".to_string(),
            Value::String(base64::engine::general_purpose::STANDARD.encode(torrent_data)),
        );
        let mut task = DownloadTask::new_torrent(gid, dir, tag, options);
        task.uris = Vec::new();
        self.enqueue(task)
    }

    pub(crate) fn add_ed2k_task(
        &self,
        uri: &str,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        let gid = generate_gid();
        let out_hint = uri
            .split('|')
            .nth(2)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        let (dir, tag) = self.resolve_routing_for_task(&options, &out_hint);
        self.enqueue(DownloadTask::new_simple_protocol(
            gid,
            TaskKind::Ed2k,
            uri.to_string(),
            out_hint,
            0,
            dir,
            tag,
            options,
        ))
    }

    pub(crate) fn add_legacy_p2p_task(
        &self,
        kind: TaskKind,
        uri: &str,
        options: Map<String, Value>,
    ) -> Result<String, String> {
        let gid = generate_gid();
        let (dir, tag) = self.resolve_routing_for_task(&options, "");
        self.enqueue(DownloadTask::new_simple_protocol(
            gid,
            kind,
            uri.to_string(),
            String::new(),
            0,
            dir,
            tag,
            options,
        ))
    }

    pub(crate) fn list_routing_rules(&self) -> Vec<TaskRoutingRule> {
        self.options().task_routing_rules()
    }

    pub(crate) fn add_routing_rule(
        &self,
        mut rule: TaskRoutingRule,
    ) -> Result<TaskRoutingRule, String> {
        if rule.id.is_empty() {
            rule.id = uuid::Uuid::new_v4().to_string();
        }
        let mut opts = lock(&self.inner.options);
        let mut rules = opts.task_routing_rules();
        rules.push(rule.clone());
        let value = serde_json::to_value(rules)
            .map_err(|e| format!("Failed to serialize routing rules: {e}"))?;
        opts.set("task-routing-rules".to_string(), value);
        Ok(rule)
    }

    pub(crate) fn update_routing_rule(&self, rule: TaskRoutingRule) -> Result<(), String> {
        let mut opts = lock(&self.inner.options);
        let mut rules = opts.task_routing_rules();
        let pos = rules.iter().position(|r| r.id == rule.id);
        match pos {
            Some(idx) => {
                rules[idx] = rule;
                let value = serde_json::to_value(rules)
                    .map_err(|e| format!("Failed to serialize routing rules: {e}"))?;
                opts.set("task-routing-rules".to_string(), value);
                Ok(())
            }
            None => Err("Rule not found".to_string()),
        }
    }

    pub(crate) fn remove_routing_rule(&self, id: &str) -> Result<(), String> {
        let mut opts = lock(&self.inner.options);
        let mut rules = opts.task_routing_rules();
        let pos = rules.iter().position(|r| r.id == id);
        match pos {
            Some(idx) => {
                rules.remove(idx);
                let value = serde_json::to_value(rules)
                    .map_err(|e| format!("Failed to serialize routing rules: {e}"))?;
                opts.set("task-routing-rules".to_string(), value);
                Ok(())
            }
            None => Err("Rule not found".to_string()),
        }
    }

    pub(crate) fn preview_routing(&self, filename: &str) -> super::routing::RoutingDecision {
        let opts = self.options();
        resolve_routing(
            &opts.task_routing_rules(),
            filename,
            &opts.dir(),
            &opts.file_category_dirs(),
        )
    }

    fn apply_stored_cookies(&self, uris: &[String], merged: &mut Map<String, Value>) {
        Self::apply_stored_cookies_from(&self.inner.cookie_store, uris, merged);
    }

    fn apply_stored_cookies_from(
        store: &CookieStore,
        uris: &[String],
        merged: &mut Map<String, Value>,
    ) {
        if merged
            .get("risuko-rpc-untrusted")
            .and_then(json_bool)
            .unwrap_or(false)
        {
            return;
        }
        let Some(primary) = uris.first() else {
            return;
        };
        let has_cookie = merged
            .get("cookie")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty())
            || merged
                .get("header")
                .map(header_contains_cookie)
                .unwrap_or(false);

        let mut matched_hosts: Vec<String> = Vec::new();
        let mut primary_entry: Option<super::cookie_store::CookieEntry> = None;
        let mut per_uri = Map::new();
        let mut any_uri_cookie = false;
        for (idx, uri) in uris.iter().enumerate() {
            let entry = store.find_for_url(uri).filter(|e| !e.cookies.is_empty());
            if let Some(entry) = entry {
                if !matched_hosts.iter().any(|h| h == &entry.host) {
                    matched_hosts.push(entry.host.clone());
                }
                if !has_cookie {
                    let is_https = uri
                        .split_once("://")
                        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"));
                    let header =
                        super::cookie_store::cookies_to_header_for(&entry.cookies, is_https);
                    if !header.is_empty() {
                        any_uri_cookie = true;
                    }
                    per_uri.insert(uri.clone(), Value::String(header));
                }
                if idx == 0 {
                    primary_entry = Some(entry);
                }
            } else if !has_cookie {
                per_uri.insert(uri.clone(), Value::String(String::new()));
            }
        }
        if let Some(entry) = primary_entry.as_ref() {
            if !has_cookie {
                let is_https = primary
                    .split_once("://")
                    .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"));
                let cookie_header =
                    super::cookie_store::cookies_to_header_for(&entry.cookies, is_https);
                if !cookie_header.is_empty() {
                    if is_https {
                        let plain =
                            super::cookie_store::cookies_to_header_for(&entry.cookies, false);
                        if plain != cookie_header {
                            merged
                                .insert(http::COOKIE_HTTP_OPTION.to_string(), Value::String(plain));
                        }
                    }
                    merged.insert("cookie".to_string(), Value::String(cookie_header));
                    merged.insert(
                        http::COOKIE_HOST_OPTION.to_string(),
                        Value::String(entry.host.clone()),
                    );
                }
            }
            let has_ua = merged
                .get("user-agent")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty());
            if !has_ua && !entry.user_agent.is_empty() {
                merged.insert(
                    "user-agent".to_string(),
                    Value::String(entry.user_agent.clone()),
                );
            }
        } else if !any_uri_cookie {
            return;
        }
        if !has_cookie && uris.len() > 1 && any_uri_cookie {
            merged.insert(
                http::COOKIE_MIRRORS_OPTION.to_string(),
                Value::Object(per_uri),
            );
        }
        for host in matched_hosts {
            store.touch(&host);
        }
    }

    /// 任务执行层取合并选项：全局选项 + 任务选项 + 浏览器 Cookie 注入。
    pub(crate) fn merged_options_for_task(&self, task: &DownloadTask) -> Map<String, Value> {
        let mut merged = self.options().merge_task_options(&task.options);
        self.apply_stored_cookies(&task.uris, &mut merged);
        merged
    }

    fn spawn_worker(&self, task: &DownloadTask, epoch: u64, token: CancelToken) {
        let Some(worker) = self.worker.clone() else {
            return;
        };
        let gid = task.gid.clone();
        let manager = self.clone();
        let task_for_thread = task.clone();
        let panic_manager = self.clone();
        let panic_gid = gid.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("risuko-worker-{gid}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker(manager, task_for_thread, epoch, token)
                }));
                if result.is_err() {
                    panic_manager.complete_worker(
                        &panic_gid,
                        epoch,
                        Err("worker panicked".to_string()),
                    );
                }
            });
        if let Err(err) = spawned {
            lock(&self.inner.active_downloads).remove(&gid);
            eprintln!("[task:{gid}] failed to spawn worker: {err}");
        }
    }

    fn try_start_next(&self) {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if self.worker.is_none() {
            return;
        }
        let max_concurrent = self.options().max_concurrent_downloads();
        let busy_gids: HashSet<String> =
            lock(&self.inner.active_downloads).keys().cloned().collect();
        {
            let tasks = lock(&self.inner.tasks);
            let busy_seeders = tasks
                .iter()
                .filter(|t| busy_gids.contains(&t.gid) && !t.holds_download_slot())
                .count();
            let active_count = busy_gids.len().saturating_sub(busy_seeders);
            let has_startable = tasks.iter().any(|t| {
                t.status == TaskStatus::Waiting
                    && !busy_gids.contains(&t.gid)
                    && (active_count < max_concurrent || !t.holds_download_slot())
            });
            if !has_startable {
                return;
            }
        }
        let max_concurrent = lock(&self.inner.options).max_concurrent_downloads();
        let busy_gids: HashSet<String> =
            lock(&self.inner.active_downloads).keys().cloned().collect();
        let active_count = {
            let tasks = lock(&self.inner.tasks);
            let busy_seeders = tasks
                .iter()
                .filter(|t| busy_gids.contains(&t.gid) && !t.holds_download_slot())
                .count();
            busy_gids.len().saturating_sub(busy_seeders)
        };
        let slots = max_concurrent.saturating_sub(active_count);
        let mut started = 0usize;
        let mut to_spawn: Vec<(DownloadTask, u64, CancelToken)> = Vec::new();
        {
            let mut tasks = lock(&self.inner.tasks);
            for task in tasks.iter_mut() {
                let holds_slot = task.holds_download_slot();
                if started >= slots && holds_slot {
                    continue;
                }
                if task.status != TaskStatus::Waiting {
                    continue;
                }
                if busy_gids.contains(&task.gid) {
                    continue;
                }
                if !task.can_be_started() {
                    continue;
                }
                task.status = TaskStatus::Active;
                task.error_code = None;
                task.error_message = None;
                task.usenet_warning = None;
                task.usenet_repair_failure = None;
                if task.kind == TaskKind::Usenet {
                    task.usenet_stage = Some("connecting".to_string());
                }
                let epoch = self.inner.epoch_seq.fetch_add(1, Ordering::SeqCst) + 1;
                let token = CancelToken::new();
                lock(&self.inner.active_downloads).insert(
                    task.gid.clone(),
                    ActiveDownload {
                        cancel_token: token.clone(),
                        epoch,
                        started_at: now_secs(),
                    },
                );
                to_spawn.push((task.clone(), epoch, token));
                self.inner.events.send(EngineEvent::DownloadStart {
                    gid: task.gid.clone(),
                });
                if holds_slot && task.status == TaskStatus::Active {
                    started += 1;
                }
            }
        }
        if !to_spawn.is_empty() {
            self.bump_rev();
            for (task, epoch, token) in to_spawn {
                self.spawn_worker(&task, epoch, token);
            }
        }
    }

    fn reconcile_active_set(&self) {
        let max_concurrent = self.options().max_concurrent_downloads();
        let to_preempt: Vec<String> = {
            let tasks = lock(&self.inner.tasks);
            let mut rank = 0usize;
            let mut preempt = Vec::new();
            for task in tasks.iter() {
                if !task.holds_download_slot() {
                    continue;
                }
                match task.status {
                    TaskStatus::Waiting if !task.can_be_started() => {}
                    TaskStatus::Active | TaskStatus::Waiting => {
                        rank += 1;
                        if rank > max_concurrent && task.status == TaskStatus::Active {
                            preempt.push(task.gid.clone());
                        }
                    }
                    _ => {}
                }
            }
            preempt
        };
        for gid in &to_preempt {
            self.preempt(gid);
        }
        self.try_start_next();
    }

    fn preempt(&self, gid: &str) {
        let should_cancel = {
            let mut tasks = lock(&self.inner.tasks);
            match tasks.iter_mut().find(|t| t.gid == gid) {
                Some(task) if task.status == TaskStatus::Active => {
                    task.status = TaskStatus::Waiting;
                    task.download_speed = 0;
                    task.upload_speed = 0;
                    self.inner.events.send(EngineEvent::DownloadPause {
                        gid: gid.to_string(),
                    });
                    self.bump_rev();
                    true
                }
                _ => false,
            }
        };
        if should_cancel {
            let token = lock(&self.inner.active_downloads)
                .get(gid)
                .map(|ad| ad.cancel_token.clone());
            if let Some(token) = token {
                token.cancel();
            }
        }
    }

    pub(crate) fn update_worker_progress(
        &self,
        gid: &str,
        epoch: u64,
        total_length: u64,
        completed_length: u64,
        download_speed: u64,
        connections: u32,
        files: Option<Vec<DownloadFile>>,
    ) {
        let valid = lock(&self.inner.active_downloads)
            .get(gid)
            .is_some_and(|ad| ad.epoch == epoch);
        if !valid {
            return;
        }
        let mut tasks = lock(&self.inner.tasks);
        if let Some(task) = tasks.iter_mut().find(|t| t.gid == gid) {
            task.total_length = total_length;
            task.completed_length = completed_length;
            task.download_speed = download_speed;
            task.connections = connections;
            if let Some(files) = files {
                task.files = files;
            }
            self.bump_rev();
        }
    }

    pub(crate) fn complete_worker(
        &self,
        gid: &str,
        epoch: u64,
        result: Result<WorkerCompletion, String>,
    ) {
        let removed = {
            let mut active = lock(&self.inner.active_downloads);
            match active.get(gid) {
                Some(ad) if ad.epoch == epoch => {
                    active.remove(gid);
                    true
                }
                _ => false,
            }
        };
        if !removed {
            return;
        }
        let mut task_completed = false;
        let mut task_failed = false;
        {
            let mut tasks = lock(&self.inner.tasks);
            if let Some(task) = tasks.iter_mut().find(|t| t.gid == gid) {
                if task.status == TaskStatus::Active {
                    match result {
                        Ok(done) => {
                            task.total_length = done.total_length;
                            task.completed_length = done.completed_length;
                            if !done.files.is_empty() {
                                task.files = done.files;
                            }
                            task.download_speed = 0;
                            task.upload_speed = 0;
                            task.error_code = None;
                            task.error_message = None;
                            task.status = TaskStatus::Complete;
                            task_completed = true;
                        }
                        Err(err) => {
                            task.download_speed = 0;
                            task.upload_speed = 0;
                            task.error_code = Some("1".to_string());
                            task.error_message = Some(err);
                            task.status = TaskStatus::Error;
                            task_failed = true;
                        }
                    }
                }
            }
            self.bump_rev();
        }
        if task_completed {
            self.inner.events.send(EngineEvent::DownloadComplete {
                gid: gid.to_string(),
                seeded: false,
            });
        } else if task_failed {
            self.inner.events.send(EngineEvent::DownloadError {
                gid: gid.to_string(),
            });
        }
        self.request_save();
        self.try_start_next();
    }

    pub(crate) fn pause(&self, gid: &str) -> Result<(), String> {
        let token = lock(&self.inner.active_downloads)
            .get(gid)
            .map(|ad| ad.cancel_token.clone());
        if let Some(token) = token {
            token.cancel();
        }
        let mut tasks = lock(&self.inner.tasks);
        match tasks.iter_mut().find(|t| t.gid == gid) {
            Some(task)
                if task.status == TaskStatus::Active || task.status == TaskStatus::Waiting =>
            {
                task.status = TaskStatus::Paused;
                task.download_speed = 0;
                task.upload_speed = 0;
                self.inner.events.send(EngineEvent::DownloadPause {
                    gid: gid.to_string(),
                });
                self.bump_rev();
                drop(tasks);
                self.request_save();
                Ok(())
            }
            _ => Err(format!("Task {gid} not found or not active")),
        }
    }

    pub(crate) fn unpause(&self, gid: &str) -> Result<(), String> {
        {
            let mut tasks = lock(&self.inner.tasks);
            let task = tasks
                .iter_mut()
                .find(|t| {
                    t.gid == gid && matches!(t.status, TaskStatus::Paused | TaskStatus::Error)
                })
                .ok_or_else(|| format!("Task {gid} not found or not paused"))?;
            task.error_code = None;
            task.error_message = None;
            task.usenet_repair_failure = None;
            task.usenet_warning = None;
            task.status = TaskStatus::Waiting;
            self.bump_rev();
        }
        self.request_save();
        self.try_start_next();
        Ok(())
    }

    pub(crate) fn restart_task(&self, gid: &str) -> Result<(), String> {
        let status = {
            let tasks = lock(&self.inner.tasks);
            let task = tasks
                .iter()
                .find(|t| t.gid == gid)
                .ok_or_else(|| format!("Task {gid} not found"))?;
            task.status
        };
        match status {
            TaskStatus::Error => return self.unpause(gid),
            TaskStatus::Removed => {}
            TaskStatus::Complete => {
                return Err(format!(
                    "Task {gid} is complete; add it again to download another copy"
                ))
            }
            _ => return Err(format!("Task {gid} is not stopped")),
        }
        {
            let mut tasks = lock(&self.inner.tasks);
            let task = tasks
                .iter_mut()
                .find(|t| t.gid == gid && t.status == TaskStatus::Removed)
                .ok_or_else(|| format!("Task {gid} is not stopped"))?;
            if task.kind == TaskKind::Usenet && task.usenet_articles_dropped() {
                return Err(format!(
                    "Task {gid} cannot be restarted: its article list is gone; add the NZB again"
                ));
            }
            task.error_code = None;
            task.error_message = None;
            task.usenet_repair_failure = None;
            task.usenet_warning = None;
            task.download_speed = 0;
            task.upload_speed = 0;
            task.status = TaskStatus::Waiting;
            self.bump_rev();
        }
        self.request_save();
        self.try_start_next();
        Ok(())
    }

    pub(crate) fn check_scheduled_tasks(&self) {
        let now = now_secs();
        let mut tasks = lock(&self.inner.tasks);
        for task in tasks.iter_mut() {
            if task.status != TaskStatus::Scheduled || task.schedule_missed {
                continue;
            }
            let Some(ts) = task.start_at else { continue };
            if now < ts {
                continue;
            }
            if now - ts <= GRACE_SECS {
                task.status = TaskStatus::Waiting;
                task.start_at = None;
                self.bump_rev();
            } else {
                task.schedule_missed = true;
                self.bump_rev();
            }
        }
        drop(tasks);
        self.try_start_next();
    }

    pub(crate) fn set_task_schedule(&self, gid: &str, start_at: u64) -> Result<(), String> {
        let now = now_secs();
        if start_at <= now {
            return Err("Schedule time must be in the future".to_string());
        }
        {
            let mut tasks = lock(&self.inner.tasks);
            let task = tasks
                .iter_mut()
                .find(|t| t.gid == gid)
                .ok_or_else(|| format!("Task {gid} not found"))?;
            if task.kind == TaskKind::Torrent {
                return Err("Scheduling torrent tasks is not supported".to_string());
            }
            if task.status.is_stopped() {
                return Err(format!("Task {gid} is already finished"));
            }
            task.status = TaskStatus::Scheduled;
            task.start_at = Some(start_at);
            task.schedule_missed = false;
            task.download_speed = 0;
            task.upload_speed = 0;
            self.bump_rev();
        }
        let token = lock(&self.inner.active_downloads)
            .get(gid)
            .map(|ad| ad.cancel_token.clone());
        if let Some(token) = token {
            token.cancel();
        }
        self.request_save();
        self.reconcile_active_set();
        Ok(())
    }

    pub(crate) fn start_task_now(&self, gid: &str) -> Result<(), String> {
        {
            let mut tasks = lock(&self.inner.tasks);
            let task = tasks
                .iter_mut()
                .find(|t| t.gid == gid)
                .ok_or_else(|| format!("Task {gid} not found"))?;
            if task.status != TaskStatus::Scheduled {
                return Err(format!("Task {gid} is not scheduled"));
            }
            task.status = TaskStatus::Waiting;
            task.start_at = None;
            task.schedule_missed = false;
            self.bump_rev();
        }
        self.request_save();
        self.reconcile_active_set();
        Ok(())
    }

    pub(crate) fn move_tasks(
        &self,
        gids: &[String],
        target_gid: &str,
        after: bool,
    ) -> Result<(), String> {
        fn reorder_group(status: TaskStatus) -> Option<u8> {
            match status {
                TaskStatus::Active => Some(0),
                TaskStatus::Waiting | TaskStatus::Paused => Some(1),
                TaskStatus::Scheduled => Some(2),
                TaskStatus::Complete | TaskStatus::Error | TaskStatus::Removed => None,
            }
        }
        {
            let mut guard = lock(&self.inner.tasks);
            let move_set: HashSet<&str> = gids.iter().map(String::as_str).collect();
            if move_set.is_empty() {
                return Err("no matching tasks to move".to_string());
            }
            let target_task = guard
                .iter()
                .find(|t| t.gid == target_gid && !move_set.contains(t.gid.as_str()))
                .ok_or_else(|| format!("target task {target_gid} not found"))?;
            let target_group = reorder_group(target_task.status)
                .ok_or_else(|| format!("target task {target_gid} cannot be reordered"))?;
            let mut matched = 0usize;
            for t in guard.iter() {
                if move_set.contains(t.gid.as_str()) {
                    if reorder_group(t.status) != Some(target_group) {
                        return Err("cannot reorder tasks across status groups".to_string());
                    }
                    matched += 1;
                }
            }
            if matched != move_set.len() {
                return Err("one or more tasks to move were not found".to_string());
            }
            let mut moved = Vec::new();
            let mut remaining = Vec::new();
            for t in std::mem::take(&mut *guard) {
                if move_set.contains(t.gid.as_str()) {
                    moved.push(t);
                } else {
                    remaining.push(t);
                }
            }
            let insert_at = remaining
                .iter()
                .position(|t| t.gid == target_gid)
                .map(|p| if after { p + 1 } else { p })
                .expect("target task was validated before splitting");
            let mut result = Vec::with_capacity(remaining.len() + moved.len());
            result.extend(remaining.drain(..insert_at));
            result.extend(moved);
            result.extend(remaining);
            *guard = result;
            self.bump_rev();
        }
        self.request_save();
        self.reconcile_active_set();
        Ok(())
    }

    pub(crate) fn retry_with_cookies(
        &self,
        gid: &str,
        cookie: Option<String>,
        user_agent: Option<String>,
    ) -> Result<(), String> {
        self.retry_http_task(gid, Some(cookie), false, user_agent)
    }

    pub(crate) fn retry_with_stored_cookies(
        &self,
        gid: &str,
        user_agent: Option<String>,
    ) -> Result<(), String> {
        self.retry_http_task(gid, None, true, user_agent)
    }

    fn retry_http_task(
        &self,
        gid: &str,
        cookie: Option<Option<String>>,
        stored: bool,
        user_agent: Option<String>,
    ) -> Result<(), String> {
        let was_active;
        {
            let mut tasks = lock(&self.inner.tasks);
            let task = tasks
                .iter_mut()
                .find(|t| t.gid == gid)
                .ok_or_else(|| format!("Task {gid} not found"))?;
            if task.kind != TaskKind::Http {
                return Err(format!("Task {gid} is not an HTTP task"));
            }
            if matches!(task.status, TaskStatus::Complete | TaskStatus::Removed) {
                return Err(format!("Task {gid} has already finished"));
            }
            if stored {
                task.options.remove("cookie");
                task.options.remove(http::COOKIE_HOST_OPTION);
            } else if let Some(Some(c)) = cookie {
                if !c.is_empty() {
                    task.options.insert("cookie".to_string(), Value::String(c));
                }
            }
            if let Some(ua) = user_agent {
                if !ua.is_empty() {
                    task.options
                        .insert("user-agent".to_string(), Value::String(ua));
                }
            }
            task.error_code = None;
            task.error_message = None;
            was_active = task.status == TaskStatus::Active;
            task.status = TaskStatus::Waiting;
            self.bump_rev();
        }
        if was_active {
            let token = lock(&self.inner.active_downloads)
                .get(gid)
                .map(|ad| ad.cancel_token.clone());
            if let Some(token) = token {
                token.cancel();
            }
        }
        self.try_start_next();
        Ok(())
    }

    pub(crate) fn remove(&self, gid: &str) -> Result<(), String> {
        let token = lock(&self.inner.active_downloads)
            .get(gid)
            .map(|ad| ad.cancel_token.clone());
        if let Some(token) = token {
            token.cancel();
        }
        let found = {
            let mut tasks = lock(&self.inner.tasks);
            match tasks.iter_mut().find(|t| t.gid == gid) {
                Some(task) => {
                    task.status = TaskStatus::Removed;
                    task.download_speed = 0;
                    task.upload_speed = 0;
                    true
                }
                None => false,
            }
        };
        if !found {
            return Err(format!("Task {gid} not found"));
        }
        self.bump_rev();
        self.request_save();
        self.inner.events.send(EngineEvent::DownloadStop {
            gid: gid.to_string(),
        });
        self.try_start_next();
        Ok(())
    }

    pub(crate) fn tell_status(&self, gid: &str, keys: &[String]) -> Result<Value, String> {
        let mask = RpcKeyMask::from_keys(keys);
        let tasks = lock(&self.inner.tasks);
        tasks
            .iter()
            .find(|t| t.gid == gid)
            .map(|t| t.to_rpc_status_masked(mask))
            .ok_or_else(|| format!("GID {gid} not found"))
    }

    pub(crate) fn tell_statuses(&self, gids: &[String], keys: &[String]) -> Value {
        if gids.is_empty() {
            return Value::Array(Vec::new());
        }
        let mask = RpcKeyMask::from_keys(keys);
        let tasks = lock(&self.inner.tasks);
        let mut indices: Vec<usize> = gids
            .iter()
            .filter_map(|gid| tasks.iter().position(|t| t.gid == *gid))
            .collect();
        indices.sort_unstable();
        indices.dedup();
        Value::Array(
            indices
                .into_iter()
                .map(|idx| tasks[idx].to_rpc_status_masked(mask))
                .collect(),
        )
    }

    pub(crate) fn tell_active(&self, keys: &[String]) -> Value {
        let mask = RpcKeyMask::from_keys(keys);
        let tasks = lock(&self.inner.tasks);
        Value::Array(
            tasks
                .iter()
                .filter(|t| t.status == TaskStatus::Active)
                .map(|t| t.to_rpc_status_masked(mask))
                .collect(),
        )
    }

    pub(crate) fn tell_waiting(&self, offset: i64, num: usize, keys: &[String]) -> Value {
        let tasks = lock(&self.inner.tasks);
        let waiting: Vec<&DownloadTask> = tasks
            .iter()
            .filter(|t| matches!(t.status, TaskStatus::Waiting | TaskStatus::Paused))
            .collect();
        Value::Array(Self::paginate_newest_first(
            &waiting,
            offset,
            num.min(10_000),
            keys,
        ))
    }

    pub(crate) fn tell_stopped(&self, offset: i64, num: usize, keys: &[String]) -> Value {
        let tasks = lock(&self.inner.tasks);
        let stopped: Vec<&DownloadTask> = tasks.iter().filter(|t| t.status.is_stopped()).collect();
        Value::Array(Self::paginate_newest_first(
            &stopped,
            offset,
            num.min(10_000),
            keys,
        ))
    }

    pub(crate) fn tell_scheduled(&self, offset: i64, num: usize, keys: &[String]) -> Value {
        let tasks = lock(&self.inner.tasks);
        let scheduled: Vec<&DownloadTask> = tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Scheduled)
            .collect();
        Value::Array(Self::paginate_newest_first(
            &scheduled,
            offset,
            num.min(10_000),
            keys,
        ))
    }

    fn paginate_newest_first(
        items: &[&DownloadTask],
        offset: i64,
        num: usize,
        keys: &[String],
    ) -> Vec<Value> {
        let mask = RpcKeyMask::from_keys(keys);
        let len = items.len();
        let (start, end) = if offset >= 0 {
            let end = len.saturating_sub(offset as usize);
            let start = end.saturating_sub(num);
            (start, end)
        } else {
            let back = usize::try_from(offset.unsigned_abs()).unwrap_or(usize::MAX);
            let start = len.saturating_sub(back);
            let end = start.saturating_add(num).min(len);
            (start, end)
        };
        items[start..end]
            .iter()
            .map(|t| t.to_rpc_status_masked(mask))
            .collect()
    }

    pub(crate) fn get_global_stat(&self) -> Value {
        let tasks = lock(&self.inner.tasks);
        let mut num_active = 0u64;
        let mut num_waiting = 0u64;
        let mut num_stopped = 0u64;
        let mut num_completed = 0u64;
        let mut num_scheduled = 0u64;
        let mut num_paused = 0u64;
        let mut dl_speed = 0u64;
        let mut ul_speed = 0u64;
        for task in tasks.iter() {
            match task.status {
                TaskStatus::Active => {
                    num_active += 1;
                    dl_speed += task.download_speed;
                    ul_speed += task.upload_speed;
                }
                TaskStatus::Waiting => num_waiting += 1,
                TaskStatus::Paused => {
                    num_waiting += 1;
                    num_paused += 1;
                }
                TaskStatus::Scheduled => {
                    num_waiting += 1;
                    num_scheduled += 1;
                }
                TaskStatus::Complete => {
                    num_stopped += 1;
                    num_completed += 1;
                }
                _ => num_stopped += 1,
            }
        }
        json!({
            "numActive": num_active.to_string(),
            "numWaiting": num_waiting.to_string(),
            "numStopped": num_stopped.to_string(),
            "numStoppedTotal": num_stopped.to_string(),
            "numCompleted": num_completed.to_string(),
            "numStoppedError": (num_stopped - num_completed).to_string(),
            "numScheduled": num_scheduled.to_string(),
            "numPaused": num_paused.to_string(),
            "downloadSpeed": dl_speed.to_string(),
            "uploadSpeed": ul_speed.to_string(),
        })
    }

    pub(crate) fn change_position(&self, gid: &str, pos: i64, how: &str) -> Result<Value, String> {
        let mut tasks = lock(&self.inner.tasks);
        let waiting: Vec<usize> = tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| matches!(t.status, TaskStatus::Waiting | TaskStatus::Paused))
            .map(|(i, _)| i)
            .collect();
        let current_waiting_pos = waiting
            .iter()
            .position(|&idx| tasks[idx].gid == gid)
            .ok_or_else(|| format!("GID {gid} not in waiting queue"))?;
        let target_waiting_pos = match how {
            "POS_SET" => pos.max(0) as usize,
            "POS_CUR" => (current_waiting_pos as i64).saturating_add(pos).max(0) as usize,
            "POS_END" => {
                if pos >= 0 {
                    waiting.len().saturating_sub(1)
                } else {
                    (waiting.len() as i64 - 1).saturating_add(pos).max(0) as usize
                }
            }
            _ => return Err("Invalid position mode".to_string()),
        };
        let target_waiting_pos = target_waiting_pos.min(waiting.len().saturating_sub(1));
        if current_waiting_pos != target_waiting_pos {
            let task_idx = waiting[current_waiting_pos];
            let task = tasks.remove(task_idx);
            let waiting_after_remove: Vec<usize> = tasks
                .iter()
                .enumerate()
                .filter(|(_, t)| matches!(t.status, TaskStatus::Waiting | TaskStatus::Paused))
                .map(|(i, _)| i)
                .collect();
            let insert_idx = if target_waiting_pos < waiting_after_remove.len() {
                waiting_after_remove[target_waiting_pos]
            } else {
                tasks.len()
            };
            tasks.insert(insert_idx, task);
            drop(tasks);
            self.bump_rev();
            self.request_save();
        }
        Ok(Value::Number(serde_json::Number::from(
            target_waiting_pos as u64,
        )))
    }

    pub(crate) fn update_task(
        &self,
        gid: &str,
        patch: TaskPatch,
    ) -> Result<UpdateTaskOutcome, String> {
        let has_uris = patch.uris.is_some();
        let has_dir = patch.dir.is_some();
        let has_out = patch.out.is_some();
        let has_trackers = patch
            .trackers
            .as_ref()
            .is_some_and(|t| t.iter().any(|s| !s.trim().is_empty()));
        let has_options = patch.options.as_ref().is_some_and(|o| !o.is_empty());
        if !has_uris && !has_dir && !has_out && !has_trackers && !has_options {
            return Err("No changes in patch".to_string());
        }
        if let Some(opts) = patch.options.as_ref() {
            for key in opts.keys() {
                if is_startup_only(key) {
                    return Err(format!(
                        "Option '{key}' can only be changed by restarting the engine"
                    ));
                }
            }
        }
        let mut normalized_uris: Option<Vec<String>> = None;
        if let Some(uris) = patch.uris.as_ref() {
            if uris.iter().any(|u| u.trim().contains(['\r', '\n'])) {
                return Err("URIs must not contain line breaks".to_string());
            }
            let cleaned: Vec<String> = uris
                .iter()
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty())
                .collect();
            if cleaned.is_empty() {
                return Err("uris must contain at least one non-empty URL".to_string());
            }
            normalized_uris = Some(decode_thunder_http_uris(cleaned)?);
        }
        let normalized_dir = patch.dir.as_ref().map(|d| d.trim().to_string());
        if let Some(d) = normalized_dir.as_ref() {
            if d.is_empty() {
                return Err("dir must not be empty".to_string());
            }
        }
        let normalized_out = match patch.out.as_ref() {
            Some(o) => {
                let trimmed = o.trim();
                if trimmed.is_empty() {
                    return Err("out must not be empty".to_string());
                }
                let clean = http::sanitize_filename(trimmed);
                if clean.is_empty() {
                    return Err("out must not be empty".to_string());
                }
                Some(clean)
            }
            None => None,
        };
        let normalized_trackers: Vec<String> = patch
            .trackers
            .unwrap_or_default()
            .into_iter()
            .flat_map(|t| split_tracker_list(&t))
            .collect();

        let (kind, was_active, old_dir, old_out, old_primary, applied, new_dir, new_out) = {
            let mut tasks = lock(&self.inner.tasks);
            let task = tasks
                .iter_mut()
                .find(|t| t.gid == gid)
                .ok_or_else(|| format!("GID {gid} not found"))?;
            if task.status.is_stopped() && task.status != TaskStatus::Error {
                return Err(format!(
                    "Task {gid} is finished ({}); edit is not supported",
                    task.status.as_str()
                ));
            }
            if let Some(uris) = normalized_uris.as_ref() {
                if uris != &task.uris {
                    match task.kind {
                        TaskKind::Http | TaskKind::M3u8 | TaskKind::Media => {
                            if let Some(bad) =
                                uris.iter().find(|uri| !is_supported_http_task_uri(uri))
                            {
                                return Err(format!("Unsupported URI scheme: {bad}"));
                            }
                        }
                        TaskKind::Ftp => {
                            if let Some(bad) = uris.iter().find(|uri| {
                                let lower = uri.to_ascii_lowercase();
                                !(lower.starts_with("ftp://")
                                    || lower.starts_with("ftps://")
                                    || lower.starts_with("sftp://"))
                            }) {
                                return Err(format!("Unsupported URI scheme: {bad}"));
                            }
                        }
                        TaskKind::Ed2k => {
                            if let Some(bad) = uris
                                .iter()
                                .find(|uri| !uri.to_ascii_lowercase().starts_with("ed2k://"))
                            {
                                return Err(format!("Unsupported URI scheme: {bad}"));
                            }
                        }
                        TaskKind::Torrent => {
                            return Err("Cannot change URIs on a torrent task".to_string());
                        }
                        TaskKind::Metalink | TaskKind::Usenet => {
                            return Err("Cannot change URIs on this task type".to_string());
                        }
                        _ => {}
                    }
                }
            }
            if task.kind == TaskKind::Torrent {
                if normalized_dir.as_ref().is_some_and(|dir| dir != &task.dir) {
                    return Err("Cannot change save path on a torrent task".to_string());
                }
                if normalized_out.as_ref().is_some_and(|out| out != &task.out) {
                    return Err("Cannot change the file name on a torrent task".to_string());
                }
            } else if !normalized_trackers.is_empty() {
                return Err("Trackers can only be added to torrent tasks".to_string());
            }
            let was_active = task.status == TaskStatus::Active;
            let old_dir = task.dir.clone();
            let old_out = task.out.clone();
            let old_primary = task.uris.first().cloned().unwrap_or_default();
            let kind = task.kind;
            let applied = apply_task_patch(
                task,
                normalized_uris.clone(),
                normalized_dir.clone(),
                normalized_out.clone(),
                &normalized_trackers,
                patch.options,
            );
            let needs_restart = was_active
                && kind != TaskKind::Torrent
                && (applied.uris_changed || applied.path_changed || applied.options_need_restart);
            if needs_restart {
                task.status = TaskStatus::Waiting;
                task.download_speed = 0;
                task.upload_speed = 0;
                self.inner.events.send(EngineEvent::DownloadPause {
                    gid: gid.to_string(),
                });
            }
            (
                kind,
                was_active,
                old_dir,
                old_out,
                old_primary,
                applied,
                task.dir.clone(),
                task.out.clone(),
            )
        };
        let needs_restart = was_active
            && kind != TaskKind::Torrent
            && (applied.uris_changed || applied.path_changed || applied.options_need_restart);
        if needs_restart {
            let token = lock(&self.inner.active_downloads)
                .get(gid)
                .map(|ad| ad.cancel_token.clone());
            if let Some(token) = token {
                token.cancel();
            }
            self.bump_rev();
        } else if applied.path_changed && kind != TaskKind::Torrent {
            let relocate_old_out = if old_out.is_empty() {
                http::sanitize_filename(&http::infer_filename_from_uri(&old_primary))
            } else {
                old_out.clone()
            };
            let new_primary = {
                let tasks = lock(&self.inner.tasks);
                tasks
                    .iter()
                    .find(|t| t.gid == gid)
                    .and_then(|t| t.uris.first().cloned())
                    .unwrap_or_default()
            };
            let relocate_new_out = if new_out.is_empty() {
                http::sanitize_filename(&http::infer_filename_from_uri(&new_primary))
            } else {
                new_out.clone()
            };
            if !relocate_old_out.is_empty() && !relocate_new_out.is_empty() {
                if let Err(e) =
                    http::relocate_partial(&old_dir, &relocate_old_out, &new_dir, &relocate_new_out)
                {
                    eprintln!("[task:{gid}] relocate_partial failed: {e}");
                }
            }
        }
        let progress_preserved = !applied.primary_uri_changed && !needs_restart;
        let trackers_added = applied.tracker_urls_to_add.len();
        self.bump_rev();
        self.request_save();
        if let Err(e) = self.save_session() {
            eprintln!("[task:{gid}] save_session after update_task failed: {e}");
        }
        self.reconcile_active_set();
        Ok(UpdateTaskOutcome {
            restarted: needs_restart,
            trackers_added,
            progress_preserved,
        })
    }

    pub(crate) fn change_option(&self, gid: &str, opts: Map<String, Value>) -> Result<(), String> {
        let mut tasks = lock(&self.inner.tasks);
        let task = tasks
            .iter_mut()
            .find(|t| t.gid == gid)
            .ok_or_else(|| format!("GID {gid} not found"))?;
        let reselect = opts.get("select-file").cloned();
        let mut opts = opts;
        if let Some(value) = reselect {
            if let Some(selection) = normalize_select_file(&value, task.files.len().max(1))? {
                opts.insert("select-file".to_string(), Value::String(selection));
            }
        }
        for (k, v) in opts {
            task.options.insert(k, v);
        }
        if task.options.contains_key("select-file")
            && matches!(task.kind, TaskKind::Metalink | TaskKind::Torrent)
            && task.status != TaskStatus::Active
            && !task.files.is_empty()
        {
            let options = task.options.clone();
            apply_select_file(&mut task.files, &options);
        }
        self.bump_rev();
        drop(tasks);
        self.request_save();
        Ok(())
    }

    pub(crate) fn change_global_option(&self, opts: Map<String, Value>) {
        let mut options = lock(&self.inner.options);
        for (k, v) in opts {
            options.set(k, v);
        }
        drop(options);
        self.reconcile_active_set();
    }

    pub(crate) fn get_option(&self, gid: &str) -> Result<Value, String> {
        let tasks = lock(&self.inner.tasks);
        tasks
            .iter()
            .find(|t| t.gid == gid)
            .map(|t| Value::Object(t.options.clone()))
            .ok_or_else(|| format!("GID {gid} not found"))
    }

    pub(crate) fn get_global_option(&self) -> Value {
        Value::Object(self.global_options())
    }

    pub(crate) fn get_peers(&self, gid: &str) -> Value {
        let tasks = lock(&self.inner.tasks);
        if let Some(task) = tasks.iter().find(|t| t.gid == gid) {
            let peers: Vec<Value> = task
                .peers
                .iter()
                .filter_map(|p| match serde_json::to_value(p) {
                    Ok(mut v) => {
                        if let Some(obj) = v.as_object_mut() {
                            let hex: String =
                                p.raw_bitfield.iter().map(|b| format!("{b:02x}")).collect();
                            obj.insert("bitfield".into(), Value::String(hex));
                        }
                        Some(v)
                    }
                    Err(_) => None,
                })
                .collect();
            Value::Array(peers)
        } else {
            Value::Array(Vec::new())
        }
    }

    pub(crate) fn set_bt_peer_blocklist(&self, _entries: Vec<String>) -> Result<Value, String> {
        Err("Torrent engine not initialized".to_string())
    }

    pub(crate) fn get_uris(&self, gid: &str) -> Result<Value, String> {
        let tasks = lock(&self.inner.tasks);
        let task = tasks
            .iter()
            .find(|t| t.gid == gid)
            .ok_or_else(|| format!("GID {gid} not found"))?;
        let uris: Vec<Value> = match task.files.first().filter(|f| !f.uris.is_empty()) {
            Some(file) => file
                .uris
                .iter()
                .map(|u| json!({ "uri": u.uri, "status": u.status }))
                .collect(),
            None => task
                .uris
                .iter()
                .enumerate()
                .map(|(i, u)| {
                    json!({
                        "uri": u,
                        "status": if i == 0 { "used" } else { "waiting" },
                    })
                })
                .collect(),
        };
        Ok(Value::Array(uris))
    }

    pub(crate) fn get_files(&self, gid: &str) -> Result<Value, String> {
        let tasks = lock(&self.inner.tasks);
        let task = tasks
            .iter()
            .find(|t| t.gid == gid)
            .ok_or_else(|| format!("GID {gid} not found"))?;
        let files: Vec<Value> = task
            .files
            .iter()
            .filter_map(|f| serde_json::to_value(f).ok())
            .collect();
        Ok(Value::Array(files))
    }

    pub(crate) fn get_servers(&self, gid: &str) -> Result<Value, String> {
        let tasks = lock(&self.inner.tasks);
        let task = tasks
            .iter()
            .find(|t| t.gid == gid)
            .ok_or_else(|| format!("GID {gid} not found"))?;
        let servers: Vec<Value> = task
            .files
            .iter()
            .map(|f| {
                let svrs: Vec<Value> = f
                    .uris
                    .iter()
                    .map(|u| {
                        let speed = task
                            .mirror_progress
                            .iter()
                            .find(|m| m.uri == u.uri)
                            .map(|m| m.speed)
                            .unwrap_or(0);
                        json!({
                            "uri": u.uri,
                            "currentUri": u.uri,
                            "downloadSpeed": speed.to_string(),
                        })
                    })
                    .collect();
                json!({ "index": f.index, "servers": svrs })
            })
            .collect();
        Ok(Value::Array(servers))
    }

    fn request_save(&self) {
        self.inner.rev.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn save_session(&self) -> Result<(), String> {
        let _gate = lock(&self.inner.save_gate);
        let rev = self.inner.rev.load(Ordering::Acquire);
        if self.inner.saved_rev.load(Ordering::Relaxed) == rev {
            return Ok(());
        }
        let data = {
            let tasks = lock(&self.inner.tasks);
            SessionManager::encode(&tasks)?
        };
        self.inner.session.write(&data)?;
        self.inner.saved_rev.store(rev, Ordering::Relaxed);
        Ok(())
    }

    fn enforce_result_cap(&self) {
        let mut tasks = lock(&self.inner.tasks);
        let stopped = tasks.iter().filter(|t| t.status.is_stopped()).count();
        if stopped <= MAX_STOPPED_RESULTS {
            return;
        }
        let mut excess = stopped - MAX_STOPPED_RESULTS;
        tasks.retain(|t| {
            if excess > 0 && t.status.is_stopped() {
                excess -= 1;
                false
            } else {
                true
            }
        });
        self.bump_rev();
    }

    pub(crate) fn purge_download_result(&self) {
        {
            let mut tasks = lock(&self.inner.tasks);
            tasks.retain(|t| !t.status.is_stopped());
            self.bump_rev();
        }
        self.request_save();
    }

    pub(crate) fn remove_download_result(&self, gid: &str) -> Result<(), String> {
        let mut tasks = lock(&self.inner.tasks);
        let before = tasks.len();
        tasks.retain(|t| !(t.gid == gid && t.status.is_stopped()));
        if tasks.len() == before {
            return Err(format!("GID {gid} not found or not stopped"));
        }
        drop(tasks);
        self.bump_rev();
        self.request_save();
        Ok(())
    }

    pub(crate) fn pause_all(&self) {
        {
            let mut tasks = lock(&self.inner.tasks);
            for task in tasks.iter_mut() {
                if task.status == TaskStatus::Active || task.status == TaskStatus::Waiting {
                    task.status = TaskStatus::Paused;
                    task.download_speed = 0;
                    task.upload_speed = 0;
                    self.inner.events.send(EngineEvent::DownloadPause {
                        gid: task.gid.clone(),
                    });
                }
            }
            self.bump_rev();
        }
        let active: Vec<CancelToken> = lock(&self.inner.active_downloads)
            .values()
            .map(|ad| ad.cancel_token.clone())
            .collect();
        for token in active {
            token.cancel();
        }
        self.request_save();
    }

    pub(crate) fn unpause_all(&self) {
        {
            let mut tasks = lock(&self.inner.tasks);
            for task in tasks.iter_mut() {
                if task.status != TaskStatus::Paused {
                    continue;
                }
                task.status = TaskStatus::Waiting;
                task.error_code = None;
                task.error_message = None;
                task.usenet_repair_failure = None;
                task.usenet_warning = None;
            }
            self.bump_rev();
        }
        self.request_save();
        self.try_start_next();
    }

    pub(crate) fn resolve_gid(&self, prefix: &str) -> Result<String, String> {
        let tasks = lock(&self.inner.tasks);
        if tasks.iter().any(|t| t.gid == prefix) {
            return Ok(prefix.to_string());
        }
        if prefix.len() < 4 {
            return Err(format!("GID prefix too short: {prefix} (minimum 4 chars)"));
        }
        let matches: Vec<&str> = tasks
            .iter()
            .filter(|t| t.gid.starts_with(prefix))
            .map(|t| t.gid.as_str())
            .collect();
        match matches.len() {
            0 => Err(format!("Task {prefix} not found")),
            1 => Ok(matches[0].to_string()),
            _ => Err(format!(
                "Ambiguous GID prefix {prefix}, matches: {}",
                matches.join(", ")
            )),
        }
    }

    pub(crate) fn tick(&self) {
        self.check_scheduled_tasks();
        self.try_start_next();
    }

    pub(crate) fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::Release);
        let active: Vec<CancelToken> = lock(&self.inner.active_downloads)
            .values()
            .map(|ad| ad.cancel_token.clone())
            .collect();
        for token in active {
            token.cancel();
        }
        let deadline = Instant::now() + SHUTDOWN_WORKER_WAIT;
        while Instant::now() < deadline {
            if lock(&self.inner.active_downloads).is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Err(e) = self.save_session() {
            eprintln!("Failed to save session on shutdown: {e}");
        }
    }

    #[cfg(test)]
    fn task_snapshot(&self, gid: &str) -> Option<DownloadTask> {
        lock(&self.inner.tasks)
            .iter()
            .find(|t| t.gid == gid)
            .cloned()
    }

    #[cfg(test)]
    fn active_len(&self) -> usize {
        lock(&self.inner.active_downloads).len()
    }

    #[cfg(test)]
    fn task_count(&self) -> usize {
        lock(&self.inner.tasks).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;

    struct TempDir(PathBuf);

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "qw-risuko-manager-{}-{}-{}",
                std::process::id(),
                now_ms(),
                TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn options(max_concurrent: usize) -> EngineOptions {
        let mut map = Map::new();
        map.insert("dir".into(), json!("."));
        map.insert(
            "max-concurrent-downloads".into(),
            json!(max_concurrent.to_string()),
        );
        EngineOptions { global: map }
    }

    fn manager(dir: &Path) -> TaskManager {
        TaskManager::new(dir, options(2), EventBroadcaster::default()).unwrap()
    }

    fn http_task(manager: &TaskManager, name: &str) -> String {
        let mut opts = Map::new();
        opts.insert("out".into(), json!(name));
        manager
            .add_http_task(vec![format!("https://example.com/{name}")], opts)
            .unwrap()
    }

    #[test]
    fn enqueue_honors_pause_and_schedule_options() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let mut paused = Map::new();
        paused.insert("out".into(), json!("paused.bin"));
        paused.insert("pause".into(), json!(true));
        let gid = mgr
            .add_http_task(vec!["https://example.com/paused".into()], paused)
            .unwrap();
        assert_eq!(mgr.task_snapshot(&gid).unwrap().status, TaskStatus::Paused);

        let mut scheduled = Map::new();
        scheduled.insert("out".into(), json!("later.bin"));
        scheduled.insert(
            "risuko-start-at".into(),
            json!((now_secs() + 60).to_string()),
        );
        let gid = mgr
            .add_http_task(vec!["https://example.com/later".into()], scheduled)
            .unwrap();
        let task = mgr.task_snapshot(&gid).unwrap();
        assert_eq!(task.status, TaskStatus::Scheduled);
        assert!(task.start_at.is_some());
    }

    #[test]
    fn queue_limits_concurrency_and_promotes_waiting_tasks() {
        let tmp = TempDir::new();
        let (tx, rx) = mpsc::channel::<(String, u64, CancelToken)>();
        let worker: WorkerLauncher = Arc::new(move |_manager, task, epoch, token| {
            tx.send((task.gid.clone(), epoch, token)).unwrap();
        });
        let mgr = TaskManager::new(&tmp.0, options(2), EventBroadcaster::default())
            .unwrap()
            .with_worker(worker);
        let a = http_task(&mgr, "a.bin");
        let b = http_task(&mgr, "b.bin");
        let c = http_task(&mgr, "c.bin");

        let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(mgr.active_len(), 2);
        assert_eq!(mgr.task_snapshot(&c).unwrap().status, TaskStatus::Waiting);
        assert_ne!(first.0, c);
        assert_ne!(second.0, c);

        mgr.complete_worker(
            &first.0,
            first.1,
            Ok(WorkerCompletion::from_task(
                &mgr.task_snapshot(&first.0).unwrap(),
            )),
        );
        let third = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(third.0, c);
        assert_eq!(
            mgr.task_snapshot(&first.0).unwrap().status,
            TaskStatus::Complete
        );
        let still_active = if first.0 == a {
            &b
        } else {
            assert_eq!(first.0, b);
            &a
        };
        assert_eq!(second.0, *still_active);
        assert_eq!(
            mgr.task_snapshot(still_active).unwrap().status,
            TaskStatus::Active
        );
        assert!(mgr.task_snapshot(&c).is_some());
    }

    #[test]
    fn pause_cancels_worker_and_unpause_requeues() {
        let tmp = TempDir::new();
        let (tx, rx) = mpsc::channel::<(String, u64, CancelToken)>();
        let worker: WorkerLauncher = Arc::new(move |_manager, task, epoch, token| {
            tx.send((task.gid.clone(), epoch, token)).unwrap();
        });
        let mgr = TaskManager::new(&tmp.0, options(1), EventBroadcaster::default())
            .unwrap()
            .with_worker(worker);
        let gid = http_task(&mgr, "a.bin");
        let (worker_gid, epoch, token) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(worker_gid, gid);
        mgr.pause(&gid).unwrap();
        assert!(token.is_cancelled());
        assert_eq!(mgr.task_snapshot(&gid).unwrap().status, TaskStatus::Paused);
        mgr.complete_worker(&gid, epoch, Err("cancelled".into()));
        assert_eq!(mgr.task_snapshot(&gid).unwrap().status, TaskStatus::Paused);
        mgr.unpause(&gid).unwrap();
        let (again, _epoch2, _token2) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(again, gid);
        assert_eq!(mgr.task_snapshot(&gid).unwrap().status, TaskStatus::Active);
    }

    #[test]
    fn scheduled_tasks_promote_within_grace_and_mark_missed() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let due = http_task(&mgr, "due.bin");
        let missed = http_task(&mgr, "missed.bin");
        {
            let mut tasks = lock(&mgr.inner.tasks);
            let now = now_secs();
            for task in tasks.iter_mut() {
                if task.gid == due {
                    task.status = TaskStatus::Scheduled;
                    task.start_at = Some(now.saturating_sub(10));
                } else if task.gid == missed {
                    task.status = TaskStatus::Scheduled;
                    task.start_at = Some(now.saturating_sub(GRACE_SECS + 10));
                }
            }
        }
        mgr.check_scheduled_tasks();
        assert_eq!(mgr.task_snapshot(&due).unwrap().status, TaskStatus::Waiting);
        let missed_task = mgr.task_snapshot(&missed).unwrap();
        assert_eq!(missed_task.status, TaskStatus::Scheduled);
        assert!(missed_task.schedule_missed);
    }

    #[test]
    fn schedule_start_now_and_move_position() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let a = http_task(&mgr, "a.bin");
        let b = http_task(&mgr, "b.bin");
        let target = now_secs() + 60;
        mgr.set_task_schedule(&a, target).unwrap();
        assert_eq!(mgr.task_snapshot(&a).unwrap().status, TaskStatus::Scheduled);
        mgr.start_task_now(&a).unwrap();
        assert_eq!(mgr.task_snapshot(&a).unwrap().status, TaskStatus::Waiting);
        assert_eq!(mgr.change_position(&b, 0, "POS_SET").unwrap(), json!(0));
        assert_eq!(mgr.task_snapshot(&b).unwrap().gid, b);
    }

    #[test]
    fn remove_restart_and_purge_results() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let gid = http_task(&mgr, "a.bin");
        mgr.remove(&gid).unwrap();
        assert_eq!(mgr.task_snapshot(&gid).unwrap().status, TaskStatus::Removed);
        mgr.restart_task(&gid).unwrap();
        assert_eq!(mgr.task_snapshot(&gid).unwrap().status, TaskStatus::Waiting);
        mgr.remove(&gid).unwrap();
        mgr.remove_download_result(&gid).unwrap();
        assert!(mgr.task_snapshot(&gid).is_none());
        assert_eq!(mgr.task_count(), 0);
    }

    #[test]
    fn tell_status_keys_and_global_stat() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let a = http_task(&mgr, "a.bin");
        let b = http_task(&mgr, "b.bin");
        mgr.pause(&b).unwrap();
        let status = mgr
            .tell_status(&a, &["gid".into(), "status".into()])
            .unwrap();
        assert_eq!(status["gid"], json!(a));
        assert_eq!(status["status"], json!("waiting"));
        assert!(status.get("totalLength").is_none());
        let active = mgr.tell_active(&[]);
        assert_eq!(active.as_array().unwrap().len(), 0);
        let waiting = mgr.tell_waiting(0, 10, &[]);
        assert_eq!(waiting.as_array().unwrap().len(), 2);
        let stat = mgr.get_global_stat();
        assert_eq!(stat["numWaiting"], json!("2"));
        assert_eq!(stat["numPaused"], json!("1"));
    }

    #[test]
    fn update_task_changes_name_and_rejects_finished_edits() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let gid = http_task(&mgr, "a.bin");
        let outcome = mgr
            .update_task(
                &gid,
                TaskPatch {
                    out: Some("renamed.bin".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(outcome.trackers_added, 0);
        let task = mgr.task_snapshot(&gid).unwrap();
        assert_eq!(task.out, "renamed.bin");
        assert_eq!(task.files[0].path, "./renamed.bin");
        assert_eq!(task.options.get("out"), Some(&json!("renamed.bin")));
        {
            let mut tasks = lock(&mgr.inner.tasks);
            tasks.iter_mut().find(|t| t.gid == gid).unwrap().status = TaskStatus::Complete;
        }
        let err = mgr
            .update_task(
                &gid,
                TaskPatch {
                    out: Some("other.bin".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.contains("finished"));
    }

    #[test]
    fn change_option_and_global_option_update_views() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let gid = http_task(&mgr, "a.bin");
        let mut opts = Map::new();
        opts.insert("header".into(), json!(["X-Test: 1"]));
        mgr.change_option(&gid, opts).unwrap();
        assert_eq!(
            mgr.get_option(&gid).unwrap().get("header"),
            Some(&json!(["X-Test: 1"]))
        );
        let mut global = Map::new();
        global.insert("max-concurrent-downloads".into(), json!("5"));
        mgr.change_global_option(global);
        assert_eq!(
            mgr.get_global_option().get("max-concurrent-downloads"),
            Some(&json!("5"))
        );
    }

    #[test]
    fn routing_rules_crud_and_resolution() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let rule = mgr
            .add_routing_rule(TaskRoutingRule {
                id: String::new(),
                label: "video".into(),
                pattern: "*.mp4".into(),
                dir: "videos".into(),
                enabled: true,
            })
            .unwrap();
        assert!(!rule.id.is_empty());
        assert_eq!(mgr.preview_routing("clip.mp4").dir, "videos");
        assert_eq!(mgr.list_routing_rules().len(), 1);
        let mut updated = rule.clone();
        updated.dir = "movies".into();
        mgr.update_routing_rule(updated).unwrap();
        assert_eq!(mgr.preview_routing("clip.mp4").dir, "movies");
        mgr.remove_routing_rule(&rule.id).unwrap();
        assert!(mgr.list_routing_rules().is_empty());
    }

    #[test]
    fn session_round_trip_restores_paused_tasks() {
        let tmp = TempDir::new();
        let gid = {
            let mgr = manager(&tmp.0);
            let gid = http_task(&mgr, "persist.bin");
            mgr.save_session().unwrap();
            gid
        };
        let mgr = manager(&tmp.0);
        let task = mgr.task_snapshot(&gid).unwrap();
        assert_eq!(task.status, TaskStatus::Waiting);
        assert_eq!(task.out, "persist.bin");
    }

    #[test]
    fn resolve_gid_supports_prefix_and_rejects_short_or_ambiguous() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let gid = http_task(&mgr, "a.bin");
        assert_eq!(mgr.resolve_gid(&gid).unwrap(), gid);
        assert_eq!(mgr.resolve_gid(&gid[..4]).unwrap(), gid);
        assert!(mgr.resolve_gid(&gid[..3]).is_err());
        let second = http_task(&mgr, "b.bin");
        {
            let mut tasks = lock(&mgr.inner.tasks);
            let first_shot = format!("{}-first", &gid[..8]);
            for task in tasks.iter_mut() {
                if task.gid == gid {
                    task.gid = first_shot.clone();
                } else if task.gid == second {
                    task.gid = format!("{}-second", &gid[..8]);
                }
            }
        }
        assert!(mgr.resolve_gid(&gid[..8]).is_err());
    }

    #[test]
    fn purges_and_pause_all_unpause_all() {
        let tmp = TempDir::new();
        let mgr = manager(&tmp.0);
        let a = http_task(&mgr, "a.bin");
        let b = http_task(&mgr, "b.bin");
        mgr.pause_all();
        assert_eq!(mgr.task_snapshot(&a).unwrap().status, TaskStatus::Paused);
        assert_eq!(mgr.task_snapshot(&b).unwrap().status, TaskStatus::Paused);
        mgr.unpause_all();
        assert_eq!(mgr.task_snapshot(&a).unwrap().status, TaskStatus::Waiting);
        mgr.remove(&a).unwrap();
        assert_eq!(mgr.task_snapshot(&a).unwrap().status, TaskStatus::Removed);
        mgr.purge_download_result();
        assert!(mgr.task_snapshot(&a).is_none());
        assert!(mgr.task_snapshot(&b).is_some());
    }
}
