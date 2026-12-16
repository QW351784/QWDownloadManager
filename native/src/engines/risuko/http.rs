//! 逐行移植自 Risuko `crates/risuko-engine/src/engine/http.rs` 的分片账本段
//! （v1.6，commit 5e2c66c）。
//!
//! 本批是 HTTP 执行层的“账本与布局”部分：`ChunkRange`/`PieceProgress`/`ChunkMeta`、
//! 断点记录（24 字节头的 `.chunk-meta` 等价 JSON）、校验器比较（强 ETag / Last-Modified）、
//! 多分片资格判定、分片尺寸选择、`.part` 命名与跨目录搬迁（含跨盘降级 + 目录 fsync）、
//! 文件名清洗、末尾超长截断、探测结果 `ProbeResult`。
//! 待搬：`PieceQueue` 调度、`piece_worker` 流式下载、镜像池与 Cloudflare 诊断、
//! 校验和验证（依赖 `hasher`）。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use reqwest::header::{HeaderMap, COOKIE};
use serde_json::{Map, Value};

const PART_SUFFIX: &str = ".part";
const DEFAULT_MIN_SPLIT_SIZE: u64 = 1024 * 1024;
pub const PIECE_SIZE: u64 = 1024 * 1024;
const META_VERSION: u32 = 2;
const MAX_PIECE_SIZE: u64 = 16 * 1024 * 1024;
const MAX_MULTI_CHUNK_LENGTH: u64 = MAX_PIECE_SIZE << 20;
const MAX_FILENAME_BYTES: usize = 255 - PART_SUFFIX.len() - CHUNK_META_SUFFIX.len() - 8;
const CHUNK_META_SUFFIX: &str = ".chunk-meta";

/// 跨盘 rename 判定，等价上游 `engine/util.rs::is_cross_device_error`。
pub(crate) fn is_cross_device_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    match e.raw_os_error() {
        #[cfg(unix)]
        Some(18) => true,
        #[cfg(windows)]
        Some(17) => true,
        _ => false,
    }
}

#[derive(Clone, Copy)]
struct ChunkRange {
    start: u64,
    end: u64,
}

impl ChunkRange {
    fn new(start: u64, end: u64) -> Self {
        debug_assert!(end >= start);
        Self { start, end }
    }

    fn to_range_header_value(self) -> String {
        format!("bytes={}-{}", self.start, self.end)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PieceProgress {
    i: u32,
    c: u32,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ChunkMeta {
    version: u32,
    content_length: u64,
    piece_size: u32,
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    pieces: Vec<PieceProgress>,
}

impl ChunkMeta {
    fn validated_elsewhere(&self, origin: &Option<String>) -> bool {
        has_resume_validator(&self.etag, &self.last_modified)
            && matches!((&self.origin, origin), (Some(saved), Some(current)) if saved != current)
    }
}

fn url_origin(uri: &str) -> Option<String> {
    let url = reqwest::Url::parse(uri).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port_or_known_default() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

fn etags_strongly_equal(a: &str, b: &str) -> bool {
    fn is_strong(tag: &str) -> bool {
        let bytes = tag.as_bytes();
        bytes.len() >= 2
            && bytes.first() == Some(&b'"')
            && bytes.last() == Some(&b'"')
            && !tag.starts_with("W/")
    }

    is_strong(a) && is_strong(b) && a == b
}

fn is_strong_etag(tag: &str) -> bool {
    etags_strongly_equal(tag, tag)
}

fn has_resume_validator(etag: &Option<String>, last_modified: &Option<String>) -> bool {
    etag.as_deref().is_some_and(is_strong_etag) || last_modified.is_some()
}

fn multi_chunk_eligible(probe: &ProbeResult, resume_multi: bool, min_split_size: u64) -> bool {
    probe.range_supported
        && (1..=MAX_MULTI_CHUNK_LENGTH).contains(&probe.content_length)
        && (resume_multi || probe.content_length / min_split_size >= 2)
}

fn choose_piece_size(content_length: u64, workers: usize) -> u64 {
    let target = content_length / (workers.max(1) as u64).saturating_mul(4);
    (target / PIECE_SIZE * PIECE_SIZE).clamp(PIECE_SIZE, MAX_PIECE_SIZE)
}

fn chunk_meta_path(part_path: &Path) -> PathBuf {
    let mut p = part_path.as_os_str().to_owned();
    p.push(CHUNK_META_SUFFIX);
    PathBuf::from(p)
}

fn part_file_path(dir: &Path, out: &str) -> PathBuf {
    let out = sanitize_filename(out);
    let name = if out.ends_with(PART_SUFFIX) {
        out
    } else {
        format!("{out}{PART_SUFFIX}")
    };
    dir.join(name)
}

pub fn relocate_partial(
    old_dir: &str,
    old_out: &str,
    new_dir: &str,
    new_out: &str,
) -> Result<bool, String> {
    if old_out.trim().is_empty() || new_out.trim().is_empty() {
        return Err("Cannot relocate partial: output name is empty".to_string());
    }
    if old_dir == new_dir && old_out == new_out {
        return Ok(false);
    }
    let old_part = part_file_path(Path::new(old_dir), old_out);
    let new_part = part_file_path(Path::new(new_dir), new_out);
    if !old_part.exists() {
        return Ok(false);
    }
    if old_part == new_part {
        return Ok(true);
    }
    let old_meta = chunk_meta_path(&old_part);
    let new_meta = chunk_meta_path(&new_part);
    if new_part.exists() || new_meta.exists() {
        let dest = if new_part.exists() {
            new_part.display().to_string()
        } else {
            new_meta.display().to_string()
        };
        return Err(format!(
            "Cannot relocate partial: destination already exists ({dest})"
        ));
    }
    if let Some(parent) = new_part.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create destination dir {}: {e}", parent.display()))?;
    }
    relocate_file_pair(&old_part, &new_part, &old_meta, &new_meta)?;
    super::resume_meta::relocate(&old_part, &new_part);
    Ok(true)
}

fn sync_path(path: &Path) -> Result<(), String> {
    let file = fs::File::open(path)
        .map_err(|e| format!("Failed to open {} for sync: {e}", path.display()))?;
    file.sync_data()
        .map_err(|e| format!("Failed to sync {}: {e}", path.display()))
}

fn sync_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let directory = fs::File::open(path)
            .map_err(|e| format!("Failed to open {} for sync: {e}", path.display()))?;
        directory
            .sync_all()
            .map_err(|e| format!("Failed to sync directory {}: {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn copy_file_durable(src: &Path, dst: &Path, what: &str) -> Result<(), String> {
    fs::copy(src, dst).map_err(|e| {
        format!(
            "Failed to copy {what} {} -> {}: {e}",
            src.display(),
            dst.display()
        )
    })?;
    sync_path(dst)
}

pub(super) fn relocate_file_pair(
    old_part: &Path,
    new_part: &Path,
    old_meta: &Path,
    new_meta: &Path,
) -> Result<(), String> {
    let meta_exists = old_meta.exists();
    match fs::rename(old_part, new_part) {
        Ok(()) => {
            if meta_exists {
                if let Err(e) = fs::rename(old_meta, new_meta) {
                    let _ = fs::rename(new_part, old_part);
                    return Err(format!(
                        "Failed to move chunk meta {}: {e}",
                        old_meta.display()
                    ));
                }
            }
            Ok(())
        }
        Err(e) if is_cross_device_error(&e) => {
            copy_file_durable(old_part, new_part, "partial").inspect_err(|_| {
                let _ = fs::remove_file(new_part);
            })?;
            if meta_exists {
                if let Err(meta_err) = copy_file_durable(old_meta, new_meta, "chunk meta") {
                    let _ = fs::remove_file(new_meta);
                    let _ = fs::remove_file(new_part);
                    return Err(meta_err);
                }
            }
            if let Some(parent) = new_part.parent() {
                if let Err(e) = sync_directory(parent) {
                    let _ = fs::remove_file(new_part);
                    if meta_exists {
                        let _ = fs::remove_file(new_meta);
                    }
                    return Err(e);
                }
            }
            if let Err(e) = fs::remove_file(old_part) {
                eprintln!(
                    "Failed to remove source partial {}: {e}",
                    old_part.display()
                );
            }
            if meta_exists {
                if let Err(e) = fs::remove_file(old_meta) {
                    eprintln!(
                        "Failed to remove source chunk meta {}: {e}",
                        old_meta.display()
                    );
                }
            }
            Ok(())
        }
        Err(e) => Err(format!(
            "Failed to move partial {}: {e}",
            old_part.display()
        )),
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    let base = if base.is_empty() || base == "." || base == ".." {
        "download".to_string()
    } else if cfg!(windows) {
        super::filename::safe_filename(&base, "download")
    } else {
        base.chars()
            .map(|c| {
                if super::filename::is_invisible_format_char(c) || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect()
    };
    super::filename::truncate_filename(&base, MAX_FILENAME_BYTES)
}

fn write_piece_meta(part_path: &Path, meta: &ChunkMeta) {
    let path = chunk_meta_path(part_path);
    if !has_resume_validator(&meta.etag, &meta.last_modified) && path.exists() {
        return;
    }
    if let Ok(json) = serde_json::to_string(meta) {
        let _ = super::resume_meta::write_file_atomically(&path, json.as_bytes());
    }
}

fn load_piece_meta(
    part_path: &Path,
    content_length: u64,
    etag: &Option<String>,
    last_modified: &Option<String>,
    origin: &Option<String>,
) -> Option<ChunkMeta> {
    let path = chunk_meta_path(part_path);
    let data = fs::read_to_string(&path).ok()?;
    let mut meta: ChunkMeta = serde_json::from_str(&data).ok()?;
    if meta.version != META_VERSION
        || meta.content_length != content_length
        || !(PIECE_SIZE..=MAX_PIECE_SIZE).contains(&u64::from(meta.piece_size))
    {
        let _ = fs::remove_file(&path);
        return None;
    }

    let file_len = match fs::metadata(part_path) {
        Ok(m) if m.len() <= content_length => m.len(),
        _ => {
            let _ = fs::remove_file(&path);
            return None;
        }
    };

    let saved_strong = meta.etag.as_deref().is_some_and(is_strong_etag);
    let current_strong = etag.as_deref().is_some_and(is_strong_etag);
    let validators_match = match (saved_strong, current_strong) {
        (true, true) => matches!(
            (&meta.etag, etag),
            (Some(saved), Some(current)) if etags_strongly_equal(saved, current)
        ),
        (false, false) => {
            matches!((&meta.last_modified, last_modified), (Some(a), Some(b)) if a == b)
        }
        _ => false,
    };
    if !validators_match && !meta.validated_elsewhere(origin) {
        let _ = fs::remove_file(&path);
        return None;
    }

    let piece_size = u64::from(meta.piece_size);
    for pp in &mut meta.pieces {
        let offset = u64::from(pp.i) * piece_size;
        let on_disk = file_len.saturating_sub(offset).min(u64::from(u32::MAX)) as u32;
        pp.c = pp.c.min(on_disk);
    }
    meta.pieces.retain(|pp| pp.c > 0);

    Some(meta)
}

fn delete_chunk_meta(part_path: &Path) {
    let path = chunk_meta_path(part_path);
    let _ = fs::remove_file(&path);
    let mut tmp = path.into_os_string();
    tmp.push(".tmp");
    let _ = fs::remove_file(tmp);
}

fn truncate_oversized_part(file: &fs::File, content_length: u64) -> std::io::Result<()> {
    if file.metadata()?.len() > content_length {
        file.set_len(content_length)?;
    }
    Ok(())
}

#[derive(Debug)]
struct ProbeResult {
    content_length: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    suggested_filename: Option<String>,
    content_type: Option<String>,
    range_supported: bool,
    final_url: Option<String>,
}

// ---------------------------------------------------------------------------
// 分片队列：1:1 移植自上游 `engine/http.rs` 的 `Piece` / `PieceQueue`（432–580）。
// 差异仅在并发原语：上游用 `tokio::sync::Notify` 异步等待，这里用
// `Mutex<u64>` 世代计数 + `Condvar` 做等价阻塞等待，语义（不漏唤醒、只在
// 有 in-flight 且无空闲分片时等待）保持一致。
// ---------------------------------------------------------------------------

const PIECE_FREE: u8 = 0;
const PIECE_INFLIGHT: u8 = 1;
const PIECE_DONE: u8 = 2;

pub(crate) struct Piece {
    pub(crate) offset: u64,
    pub(crate) length: u32,
    pub(crate) completed: std::sync::Arc<std::sync::atomic::AtomicU32>,
    state: std::sync::atomic::AtomicU8,
}

pub(crate) struct PieceQueue {
    pub(crate) pieces: Vec<Piece>,
    pub(crate) piece_size: u64,
    next_hint: std::sync::atomic::AtomicUsize,
    free_count: std::sync::atomic::AtomicUsize,
    inflight_count: std::sync::atomic::AtomicUsize,
    done_count: std::sync::atomic::AtomicUsize,
    changed: (std::sync::Mutex<u64>, std::sync::Condvar),
}

impl PieceQueue {
    #[cfg(test)]
    fn new(content_length: u64) -> Self {
        Self::with_piece_size(content_length, PIECE_SIZE)
    }

    pub(crate) fn with_piece_size(content_length: u64, piece_size: u64) -> Self {
        assert!(content_length > 0);
        let n = content_length.div_ceil(piece_size) as usize;
        let mut pieces = Vec::with_capacity(n);
        for i in 0..n {
            let offset = i as u64 * piece_size;
            let length = std::cmp::min(piece_size, content_length - offset) as u32;
            pieces.push(Piece {
                offset,
                length,
                completed: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
                state: std::sync::atomic::AtomicU8::new(PIECE_FREE),
            });
        }
        Self {
            pieces,
            piece_size,
            next_hint: std::sync::atomic::AtomicUsize::new(0),
            free_count: std::sync::atomic::AtomicUsize::new(n),
            inflight_count: std::sync::atomic::AtomicUsize::new(0),
            done_count: std::sync::atomic::AtomicUsize::new(0),
            changed: (std::sync::Mutex::new(0), std::sync::Condvar::new()),
        }
    }

    pub(crate) fn claim_next(&self) -> Option<usize> {
        let n = self.pieces.len();
        if n == 0 || self.free_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let start = self.next_hint.load(Ordering::Relaxed) % n;
        for di in 0..n {
            let i = (start + di) % n;
            let p = &self.pieces[i];
            if p.state
                .compare_exchange(
                    PIECE_FREE,
                    PIECE_INFLIGHT,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                self.free_count.fetch_sub(1, Ordering::AcqRel);
                self.inflight_count.fetch_add(1, Ordering::AcqRel);
                self.next_hint.store(i + 1, Ordering::Relaxed);
                return Some(i);
            }
        }
        None
    }

    fn transition_state(&self, idx: usize, next: u8) {
        let prev = self.pieces[idx].state.swap(next, Ordering::AcqRel);
        if prev == next {
            return;
        }
        match prev {
            PIECE_FREE => {
                self.free_count.fetch_sub(1, Ordering::AcqRel);
            }
            PIECE_INFLIGHT => {
                self.inflight_count.fetch_sub(1, Ordering::AcqRel);
            }
            PIECE_DONE => {
                self.done_count.fetch_sub(1, Ordering::AcqRel);
            }
            _ => {}
        }
        match next {
            PIECE_FREE => {
                self.free_count.fetch_add(1, Ordering::AcqRel);
            }
            PIECE_INFLIGHT => {
                self.inflight_count.fetch_add(1, Ordering::AcqRel);
            }
            PIECE_DONE => {
                self.done_count.fetch_add(1, Ordering::AcqRel);
            }
            _ => {}
        }
    }

    fn notify_change(&self) {
        let mut gen = self.changed.0.lock().unwrap_or_else(|e| e.into_inner());
        *gen = gen.wrapping_add(1);
        self.changed.1.notify_all();
    }

    pub(crate) fn release(&self, idx: usize) {
        self.transition_state(idx, PIECE_FREE);
        let cur = self.next_hint.load(Ordering::Relaxed);
        if idx < cur {
            self.next_hint.store(idx, Ordering::Relaxed);
        }
        self.notify_change();
    }

    pub(crate) fn has_inflight(&self) -> bool {
        self.inflight_count.load(Ordering::Acquire) > 0
    }

    pub(crate) fn has_free(&self) -> bool {
        self.free_count.load(Ordering::Acquire) > 0
    }

    pub(crate) fn complete(&self, idx: usize) {
        self.transition_state(idx, PIECE_DONE);
        self.notify_change();
    }

    /// 等到「还有 in-flight 分片且已无空闲分片」这一状态发生变化；其它情况立即返回。
    pub(crate) fn wait_for_change(&self) {
        self.wait_for_change_timeout(None);
    }

    /// 带超时版本；返回 true 表示确实等待过（条件成立），false 表示无需等待。
    pub(crate) fn wait_for_change_timeout(&self, timeout: Option<std::time::Duration>) -> bool {
        if !(self.has_inflight() && !self.has_free()) {
            return false;
        }
        let mut guard = self.changed.0.lock().unwrap_or_else(|e| e.into_inner());
        let gen = *guard;
        while *guard == gen && self.has_inflight() && !self.has_free() {
            guard = match timeout {
                Some(t) => match self.changed.1.wait_timeout(guard, t) {
                    Ok((g, _)) => g,
                    Err(e) => e.into_inner().0,
                },
                None => self
                    .changed
                    .1
                    .wait(guard)
                    .unwrap_or_else(|e| e.into_inner()),
            };
        }
        true
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.done_count.load(Ordering::Acquire) == self.pieces.len()
    }
}

const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 60;
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 60;
const DEFAULT_NZB_BODY_TIMEOUT_SECS: u64 = 30;
const DEFAULT_LOWEST_SPEED_TIMEOUT_SECS: u64 = 30;

/// 1:1 移植自上游 `StallWatchdog`：低于 `lowest-speed-limit` 持续
/// `lowest-speed-limit-timeout` 秒即置位中止标记。
#[derive(Clone)]
pub(crate) struct StallWatchdog {
    pub(crate) lowest_speed: u64,
    pub(crate) timeout: std::time::Duration,
    pub(crate) flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl StallWatchdog {
    pub(crate) fn disabled() -> Self {
        Self {
            lowest_speed: 0,
            timeout: std::time::Duration::ZERO,
            flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(crate) fn from_options(options: &Map<String, Value>) -> Self {
        let lowest_speed = options
            .get("lowest-speed-limit")
            .map(super::limits::parse_speed_limit)
            .unwrap_or(0);
        let timeout = parse_duration_secs_option(
            options.get("lowest-speed-limit-timeout"),
            DEFAULT_LOWEST_SPEED_TIMEOUT_SECS,
        );
        Self {
            lowest_speed,
            timeout,
            flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.lowest_speed > 0 && !self.timeout.is_zero()
    }

    pub(crate) fn tripped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

pub(crate) fn parse_duration_secs_option(v: Option<&Value>, default: u64) -> std::time::Duration {
    let secs = v
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .unwrap_or(default);
    std::time::Duration::from_secs(secs)
}

fn _assert_ordering_imported() {}

// ---------------------------------------------------------------------------
// 续传侧车探测 + Cloudflare 拦截判定：1:1 移植自上游 `engine/http.rs`
// （`snapshot_piece_meta` 314–350、`probe_from_sidecar` 1789–1810、
// `CLOUDFLARE_MARKER`/`looks_like_cloudflare_block` 1812–1843、
// `headers_have_cookie_name`/`cookie_header_has_name` 1845–1863）。
// ---------------------------------------------------------------------------

/// 由当前分片进度生成 `.chunk-meta` 快照；无强校验器时不写分片表（与上游一致）。
pub(crate) fn snapshot_piece_meta(
    queue: &PieceQueue,
    content_length: u64,
    etag: &Option<String>,
    last_modified: &Option<String>,
    origin: &Option<String>,
) -> ChunkMeta {
    let pieces: Vec<PieceProgress> = if has_resume_validator(etag, last_modified) {
        queue
            .pieces
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let c = p.completed.load(Ordering::Relaxed);
                if c == 0 {
                    None
                } else {
                    Some(PieceProgress { i: i as u32, c })
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    ChunkMeta {
        version: META_VERSION,
        content_length,
        piece_size: queue.piece_size as u32,
        etag: etag.clone(),
        last_modified: last_modified.clone(),
        origin: origin.clone(),
        pieces,
    }
}

/// 从磁盘上的 `.chunk-meta` 反推探测结果：版本/长度/校验器任一不符即放弃。
pub(crate) fn probe_from_sidecar(part_path: &Path) -> Option<ProbeResult> {
    let data = fs::read_to_string(chunk_meta_path(part_path)).ok()?;
    let meta: ChunkMeta = serde_json::from_str(&data).ok()?;
    let file_len = fs::metadata(part_path).ok()?.len();
    if meta.version != META_VERSION
        || meta.content_length == 0
        || file_len > meta.content_length
        || !has_resume_validator(&meta.etag, &meta.last_modified)
    {
        return None;
    }
    Some(ProbeResult {
        content_length: meta.content_length,
        etag: meta.etag,
        last_modified: meta.last_modified,
        suggested_filename: None,
        content_type: None,
        range_supported: true,
        final_url: None,
    })
}

pub const CLOUDFLARE_MARKER: &str = "[cloudflare-challenge]";

/// 403/429/503 且带 `cf-ray`、`server: cloudflare` 或 `cf-mitigated: challenge` 即判为 CF 拦截。
pub(crate) fn looks_like_cloudflare_block(headers: &HeaderMap, status: u16) -> bool {
    if !matches!(status, 403 | 429 | 503) {
        return false;
    }
    let header_str = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_ascii_lowercase())
    };

    if headers.get("cf-ray").is_some() {
        return true;
    }
    if let Some(server) = header_str("server") {
        if server.contains("cloudflare") {
            return true;
        }
    }
    if let Some(mitigated) = header_str("cf-mitigated") {
        if mitigated.contains("challenge") {
            return true;
        }
    }
    false
}

pub(crate) fn headers_have_cookie_name(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(COOKIE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|raw| cookie_header_has_name(raw, name))
}

pub(crate) fn cookie_header_has_name(raw: &str, name: &str) -> bool {
    raw.split(';')
        .filter_map(|kv| kv.split('=').next())
        .map(str::trim)
        .any(|cookie_name| cookie_name.eq_ignore_ascii_case(name))
}

// ---------------------------------------------------------------------------
// 错误分类与退避：1:1 移植自上游 `engine/http.rs`
// （`cloudflare_error` 1946–1954、`loggable_headers` 1956–1974、
// `cancellable_sleep` 2018–2024、`http_error_status` 3007–3009、
// `charge_retry_if_no_progress` 3011–3019、`partial_error_backoff` 3021–3026、
// `PieceDownloadError` 3028–3034、`infer_filename_from_uri`/`url_decode` 4518–4584、
// `initial_part_path` 2012–2024）。
// ---------------------------------------------------------------------------

const PARTIAL_ERROR_BACKOFF_STEP: std::time::Duration = std::time::Duration::from_millis(50);
const PARTIAL_ERROR_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_millis(250);

pub(crate) fn cloudflare_error(uri: &str, status: u16) -> String {
    let host = reqwest::Url::parse(uri)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "unknown".to_string());
    format!("{CLOUDFLARE_MARKER} host={host} status={status}")
}

/// 打印请求/响应头时剔除凭据类字段。
pub(crate) fn loggable_headers(headers: &HeaderMap) -> String {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let name_str = name.as_str();
            if matches!(
                name_str.to_lowercase().as_str(),
                "authorization" | "set-cookie" | "cookie" | "proxy-authorization"
            ) {
                None
            } else {
                Some(format!("{}: {:?}", name_str, value))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn http_error_status(error: &str) -> Option<u16> {
    error.strip_prefix("HTTP error: ")?.trim().parse().ok()
}

/// 无进展才计入重试预算；有任何字节落盘则清零。
pub(crate) fn charge_retry_if_no_progress(retry_count: &mut u32, downloaded: u64) -> bool {
    if downloaded > 0 {
        *retry_count = 0;
        false
    } else {
        *retry_count = retry_count.saturating_add(1);
        true
    }
}

pub(crate) fn partial_error_backoff(error_streak: u32) -> std::time::Duration {
    PARTIAL_ERROR_BACKOFF_STEP
        .saturating_mul(error_streak.max(1))
        .min(PARTIAL_ERROR_BACKOFF_MAX)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PieceDownloadError {
    Cancelled,
    Changed(String),
    Source(String),
    Storage(String),
}

/// 可取消睡眠（阻塞版）：返回 false 表示期间被取消。
pub(crate) fn cancellable_sleep(
    cancel_token: &super::mirror::CancelToken,
    dur: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + dur;
    loop {
        if cancel_token.is_cancelled() {
            return false;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(std::time::Duration::from_millis(20)));
    }
}

pub fn url_decode(s: &str) -> String {
    percent_encoding::percent_decode_str(s)
        .decode_utf8_lossy()
        .into_owned()
}

pub fn infer_filename_from_uri(uri: &str) -> String {
    let without_hash = uri.split('#').next().unwrap_or(uri);
    let without_query = without_hash.split('?').next().unwrap_or(without_hash);
    let candidate = without_query.rsplit('/').next().unwrap_or("").trim();
    if candidate.is_empty() || !candidate.contains('.') {
        "download".to_string()
    } else {
        url_decode(candidate)
    }
}

/// 依据目录/输出名/URI 推导 `.part` 路径（`.part` 已是后缀则不重复追加）。
pub(crate) fn initial_part_path(dir: &str, out: &str, uri: &str) -> PathBuf {
    let name = if out.is_empty() {
        sanitize_filename(&infer_filename_from_uri(uri))
    } else {
        sanitize_filename(out)
    };
    let part_name = if name.ends_with(PART_SUFFIX) {
        name
    } else {
        format!("{name}{PART_SUFFIX}")
    };
    Path::new(dir).join(part_name)
}

// ---------------------------------------------------------------------------
// 单分片流式下载：1:1 移植自上游 `engine/http.rs`
// （`ContentRange`/`parse_content_range` 3538–3563、`download_piece_stream` 3272–3540）。
// 差异：异步字节流 → 阻塞 `Read`；上游 `ChunkWriter` 独立任务 → 同线程
// `PositionedWriter`（同样按绝对偏移写入并把字节计入 `completed`/分片计数）。
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ContentRange {
    pub start: u64,
    pub end: u64,
    pub total: Option<u64>,
}

pub(crate) fn parse_content_range(value: &str) -> Option<ContentRange> {
    let value = value.trim();
    let (unit, rest) = value.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (span, total) = rest.trim().split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok()?),
    };
    Some(ContentRange { start, end, total })
}

/// 按绝对偏移写入的定位写入器：超出区间上限的字节直接丢弃，
/// 每次成功写入都累加全局 `completed`、可选 worker 计数与分片计数。
struct PositionedWriter {
    file: std::sync::Arc<std::fs::File>,
    pos: u64,
    limit: u64,
    completed: std::sync::Arc<AtomicU64>,
    worker_completed: Option<std::sync::Arc<AtomicU64>>,
    piece_completed: std::sync::Arc<AtomicU32>,
}

impl PositionedWriter {
    fn write_chunk(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let room = self.limit.saturating_sub(self.pos);
        if room == 0 {
            return Ok(0);
        }
        let take = std::cmp::min(room, buf.len() as u64) as usize;
        if take == 0 {
            return Ok(0);
        }
        let written = write_all_at(&self.file, &buf[..take], self.pos)?;
        self.pos += written as u64;
        self.completed.fetch_add(written as u64, Ordering::Relaxed);
        if let Some(w) = &self.worker_completed {
            w.fetch_add(written as u64, Ordering::Relaxed);
        }
        self.piece_completed
            .fetch_add(written as u32, Ordering::Relaxed);
        Ok(written)
    }
}

#[cfg(unix)]
fn write_all_at(file: &std::fs::File, mut buf: &[u8], mut pos: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    let total = buf.len();
    while !buf.is_empty() {
        match file.write_at(buf, pos) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ))
            }
            Ok(n) => {
                buf = &buf[n..];
                pos += n as u64;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

#[cfg(windows)]
fn write_all_at(file: &std::fs::File, mut buf: &[u8], mut pos: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    let total = buf.len();
    while !buf.is_empty() {
        match file.seek_write(buf, pos) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ))
            }
            Ok(n) => {
                buf = &buf[n..];
                pos += n as u64;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn download_piece_stream(
    client: &reqwest::blocking::Client,
    uri: &str,
    headers: &HeaderMap,
    range: ChunkRange,
    file: &std::sync::Arc<std::fs::File>,
    completed: &std::sync::Arc<AtomicU64>,
    cancel_token: &super::mirror::CancelToken,
    throttle: &super::limits::Throttle,
    expected_etag: Option<&str>,
    expected_last_modified: Option<&str>,
    worker_completed: Option<&std::sync::Arc<AtomicU64>>,
    piece_completed: &std::sync::Arc<AtomicU32>,
    expected_total: Option<u64>,
    idle_timeout: Option<std::time::Duration>,
    final_url: &mut Option<String>,
) -> Result<(), PieceDownloadError> {
    use reqwest::header::{
        ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, ETAG, IF_MATCH, IF_UNMODIFIED_SINCE,
        RANGE,
    };

    if cancel_token.is_cancelled() {
        return Err(PieceDownloadError::Cancelled);
    }

    // 先带用户头，再强制 identity，避免压缩体落到解码后的偏移
    let mut req = client
        .get(uri)
        .headers(headers.clone())
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, range.to_range_header_value());

    let strong_expected_etag = expected_etag.filter(|etag| etags_strongly_equal(etag, etag));

    if let Some(etag) = strong_expected_etag {
        if let Ok(v) = reqwest::header::HeaderValue::from_str(etag) {
            req = req.header(IF_MATCH, v);
        }
    }

    if strong_expected_etag.is_none() {
        if let Some(lm) = expected_last_modified {
            if let Ok(v) = reqwest::header::HeaderValue::from_str(lm) {
                req = req.header(IF_UNMODIFIED_SINCE, v);
            }
        }
    }

    if let Some(limit) = idle_timeout {
        req = req.timeout(limit);
    }

    let mut resp = req
        .send()
        .map_err(|e| PieceDownloadError::Source(format!("HTTP request failed: {e}")))?;

    let status = resp.status().as_u16();

    if looks_like_cloudflare_block(resp.headers(), status) {
        let err = cloudflare_error(uri, status);
        drain_blocking_response(&mut resp);
        return Err(PieceDownloadError::Source(err));
    }

    if let Some(expected) = strong_expected_etag.filter(|_| status == 200 || status == 206) {
        let mismatch = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|actual| !etags_strongly_equal(actual, expected));
        if mismatch {
            drop(resp);
            return Err(PieceDownloadError::Changed(
                "Server file changed (ETag mismatch), aborting download".to_string(),
            ));
        }
    }

    if status == 412 && (strong_expected_etag.is_some() || expected_last_modified.is_some()) {
        drop(resp);
        return Err(PieceDownloadError::Changed(
            "Server file changed (precondition failed), aborting download".to_string(),
        ));
    }

    if status >= 400 {
        let safe_headers = loggable_headers(resp.headers());
        let body_len = resp.content_length().unwrap_or(0);
        const MAX_SNIPPET_BYTES: usize = 256;
        let snippet = if body_len > 0 {
            let buf = read_body_prefix_blocking(&mut resp, MAX_SNIPPET_BYTES);
            String::from_utf8_lossy(&buf).to_string()
        } else {
            "<empty body>".to_string()
        };
        eprintln!(
            "Piece request got HTTP {status} for range {}; safe_headers=[{safe_headers}]; \
             body_len={body_len}; body_snippet={snippet:?}",
            range.to_range_header_value()
        );
        return Err(PieceDownloadError::Source(format!("HTTP error: {status}")));
    }

    if status != 206 {
        return Err(PieceDownloadError::Source(format!(
            "Expected 206 Partial Content with matching Content-Range, got {status}"
        )));
    }
    let Some(cr) = resp
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
    else {
        return Err(PieceDownloadError::Source(
            "Expected 206 Partial Content with matching Content-Range, \
             but Content-Range header is missing"
                .to_string(),
        ));
    };
    let Some(parsed) = parse_content_range(cr) else {
        return Err(PieceDownloadError::Source(format!(
            "Malformed Content-Range header: {cr:?}"
        )));
    };
    if parsed.start != range.start {
        return Err(PieceDownloadError::Source(format!(
            "Expected 206 Partial Content with matching Content-Range: \
             requested start {} but got {}",
            range.start, parsed.start
        )));
    }
    if let (Some(want_total), Some(got_total)) = (expected_total, parsed.total) {
        if got_total != want_total {
            return Err(PieceDownloadError::Source(format!(
                "mirror size mismatch: expected total {want_total} but got \
                 {got_total} (serving a different file)"
            )));
        }
    }

    let content_encoding = resp
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if !content_encoding.is_empty() && !content_encoding.eq_ignore_ascii_case("identity") {
        return Err(PieceDownloadError::Source(format!(
            "Server answered the range request with Content-Encoding: {content_encoding}"
        )));
    }
    *final_url = Some(resp.url().to_string());

    let max_bytes = range.end - range.start + 1;
    let mut writer = PositionedWriter {
        file: std::sync::Arc::clone(file),
        pos: range.start,
        limit: range.start + max_bytes,
        completed: std::sync::Arc::clone(completed),
        worker_completed: worker_completed.cloned(),
        piece_completed: std::sync::Arc::clone(piece_completed),
    };

    let mut buf = vec![0u8; 64 * 1024];
    let mut received: u64 = 0;
    loop {
        if cancel_token.is_cancelled() {
            return Err(PieceDownloadError::Cancelled);
        }
        let n = match std::io::Read::read(&mut resp, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(PieceDownloadError::Source(format!("Stream error: {e}")));
            }
        };
        let room = (max_bytes - received) as usize;
        let n = std::cmp::min(n, room);
        throttle.acquire(n);
        if let Err(e) = writer.write_chunk(&buf[..n]) {
            return Err(PieceDownloadError::Storage(format!("write failed: {e}")));
        }
        received += n as u64;
        if received >= max_bytes {
            return Ok(());
        }
    }

    if received < max_bytes {
        return Err(PieceDownloadError::Source(
            "Stream error: unexpected EOF".to_string(),
        ));
    }
    Ok(())
}

fn read_body_prefix_blocking(resp: &mut reqwest::blocking::Response, cap: usize) -> Vec<u8> {
    let mut buf = vec![0u8; cap];
    let mut filled = 0usize;
    while filled < cap {
        match std::io::Read::read(resp, &mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => break,
        }
    }
    buf.truncate(filled);
    buf
}

fn drain_blocking_response(resp: &mut reqwest::blocking::Response) {
    const MAX_DRAIN_BYTES: usize = 64 * 1024;
    let mut sink = vec![0u8; 8 * 1024];
    let mut drained = 0usize;
    while drained < MAX_DRAIN_BYTES {
        match std::io::Read::read(resp, &mut sink) {
            Ok(0) => break,
            Ok(n) => drained += n,
            Err(_) => break,
        }
    }
}

/// 逐行移植自上游 `piece_worker`（阻塞版）：领片 → 选镜像 → 带租约下载 → 记账/重试。
/// 与上游唯一差异：异步 `select!` 换为 50ms 超时轮询 `wait_for_change_timeout`。
#[allow(clippy::too_many_arguments)]
pub(crate) fn piece_worker(
    worker_id: usize,
    client: &reqwest::blocking::Client,
    pool: std::sync::Arc<super::mirror::MirrorPool>,
    mirror_headers: &[HeaderMap],
    file: std::sync::Arc<std::fs::File>,
    queue: std::sync::Arc<PieceQueue>,
    completed: std::sync::Arc<AtomicU64>,
    cancel_token: super::mirror::CancelToken,
    throttle: super::limits::Throttle,
    expected_etag: Option<String>,
    expected_last_modified: Option<String>,
    expected_total: Option<u64>,
    worker_completed: Option<std::sync::Arc<AtomicU64>>,
    max_retries: u32,
    idle_timeout: Option<std::time::Duration>,
) -> Result<(), String> {
    let mut retry_count: u32 = 0;
    let mut source_error_streak: u32 = 0;
    loop {
        if cancel_token.is_cancelled() {
            return Err("Download cancelled".to_string());
        }

        let idx = match queue.claim_next() {
            Some(i) => i,
            None if queue.has_inflight() => {
                pool.begin_endgame();
                if !queue.wait_for_change_timeout(Some(std::time::Duration::from_millis(50))) {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                continue;
            }
            None => return Ok(()),
        };

        let piece_offset = queue.pieces[idx].offset;
        let piece_length = queue.pieces[idx].length;
        let piece_completed = std::sync::Arc::clone(&queue.pieces[idx].completed);

        let already = piece_completed.load(Ordering::Relaxed);
        if already >= piece_length {
            queue.complete(idx);
            continue;
        }

        let range = ChunkRange::new(
            piece_offset + already as u64,
            piece_offset + piece_length as u64 - 1,
        );

        let (mirror_idx, mirror_key) = loop {
            match pool.acquire() {
                Some(picked) => break picked,
                None => {
                    if !pool.has_live() {
                        queue.release(idx);
                        return Err(format!(
                            "Worker {worker_id}: all mirrors failed on piece {idx}"
                        ));
                    }
                    if cancel_token.is_cancelled() {
                        queue.release(idx);
                        return Err("Download cancelled".to_string());
                    }
                    if !cancellable_sleep(&cancel_token, std::time::Duration::from_millis(50)) {
                        queue.release(idx);
                        return Err("Download cancelled".to_string());
                    }
                }
            }
        };
        let base_headers = match mirror_headers
            .get(mirror_idx)
            .or_else(|| mirror_headers.first())
        {
            Some(h) => h,
            None => {
                pool.release(&mirror_key);
                queue.release(idx);
                return Err(format!("Worker {worker_id}: no mirror headers available"));
            }
        };
        let (uri, headers, used_resolved) = pool.target(mirror_idx, base_headers);
        let headers = &headers;
        let started = std::time::Instant::now();
        let mut observed_url: Option<String> = None;
        let transfer = cancel_token.child_token();
        pool.lease(
            idx,
            super::mirror::PieceLease {
                mirror: mirror_idx,
                started,
                start_completed: already,
                length: piece_length,
                completed: std::sync::Arc::clone(&piece_completed),
                stop: transfer.clone(),
            },
        );

        let outcome = download_piece_stream(
            client,
            &uri,
            headers,
            range,
            &file,
            &completed,
            &transfer,
            &throttle,
            expected_etag.as_deref(),
            expected_last_modified.as_deref(),
            worker_completed.as_ref(),
            &piece_completed,
            expected_total,
            idle_timeout,
            &mut observed_url,
        );
        pool.end_lease(idx);
        pool.release(&mirror_key);
        if !used_resolved {
            if let Some(final_url) = observed_url.as_deref() {
                pool.record_resolved(mirror_idx, final_url);
            }
        }

        let now_completed = piece_completed.load(Ordering::Relaxed);
        let downloaded = (now_completed as u64).saturating_sub(already as u64);

        if matches!(outcome, Err(PieceDownloadError::Cancelled)) && !cancel_token.is_cancelled() {
            if downloaded > 0 {
                pool.record_success(&mirror_key, downloaded, started.elapsed().as_secs_f64());
            }
            if now_completed >= piece_length {
                queue.complete(idx);
            } else {
                queue.release(idx);
            }
            continue;
        }

        match outcome {
            Ok(()) => {
                source_error_streak = 0;
                if now_completed >= piece_length {
                    pool.record_success(&mirror_key, downloaded, started.elapsed().as_secs_f64());
                    queue.complete(idx);
                    retry_count = 0;
                } else if now_completed > already {
                    pool.record_success(&mirror_key, downloaded, started.elapsed().as_secs_f64());
                    queue.release(idx);
                    retry_count = 0;
                } else {
                    queue.release(idx);
                    charge_retry_if_no_progress(&mut retry_count, downloaded);
                    if retry_count > max_retries {
                        return Err(format!(
                            "Worker {worker_id} failed after {max_retries} retries on \
                             piece {idx}: server closed stream early"
                        ));
                    }
                    eprintln!(
                        "Worker {worker_id} piece {idx} attempt \
                         {retry_count}/{max_retries}: early EOF, will retry"
                    );
                    if !cancellable_sleep(
                        &cancel_token,
                        std::time::Duration::from_secs(retry_count as u64),
                    ) {
                        return Err("Download cancelled".to_string());
                    }
                }
            }
            Err(PieceDownloadError::Cancelled) => {
                queue.release(idx);
                return Err("Download cancelled".to_string());
            }
            Err(PieceDownloadError::Changed(error)) => {
                queue.release(idx);
                pool.mark_changed();
                cancel_token.cancel();
                return Err(format!("Worker {worker_id}: {error}"));
            }
            Err(PieceDownloadError::Storage(error)) => {
                queue.release(idx);
                return Err(format!(
                    "Worker {worker_id} local storage failure on piece {idx}: {error}"
                ));
            }
            Err(PieceDownloadError::Source(error)) => {
                queue.release(idx);
                if used_resolved && matches!(http_error_status(&error), Some(401 | 403 | 404 | 410))
                {
                    eprintln!("Cached redirect target rejected ({error}); re-resolving");
                    pool.forget_resolved(mirror_idx);
                    continue;
                }
                source_error_streak = source_error_streak.saturating_add(1);
                if !charge_retry_if_no_progress(&mut retry_count, downloaded) {
                    pool.record_success(&mirror_key, downloaded, started.elapsed().as_secs_f64());
                    let backoff = partial_error_backoff(source_error_streak);
                    eprintln!(
                        "Worker {worker_id} piece {idx} on {mirror_key} failed after writing \
                         {downloaded} bytes: {error}; retry budget reset, retrying in {}ms",
                        backoff.as_millis()
                    );
                    if !cancellable_sleep(&cancel_token, backoff) {
                        return Err("Download cancelled".to_string());
                    }
                    continue;
                }
                pool.record_failure(&mirror_key);
                if retry_count > max_retries {
                    return Err(format!(
                        "Worker {worker_id} failed after {max_retries} retries on \
                         piece {idx}: {error}"
                    ));
                }
                eprintln!(
                    "Worker {worker_id} piece {idx} on {mirror_key} attempt \
                     {retry_count}/{max_retries}: {error}, will retry"
                );
                if !cancellable_sleep(
                    &cancel_token,
                    std::time::Duration::from_secs(retry_count as u64),
                ) {
                    return Err("Download cancelled".to_string());
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 校验和验证：1:1 移植自 Risuko 上游 `engine/http.rs`（623–835），阻塞版。
// 差异：`tokio::task::spawn_blocking(...).await` 直接在调用线程执行。
// ---------------------------------------------------------------------------

fn parse_whole_checksum_option(
    options: &Map<String, Value>,
) -> Result<Option<super::hasher::WholeChecksum>, String> {
    match options.get("checksum").and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => super::hasher::WholeChecksum::parse(s.trim()).map(Some),
        _ => Ok(None),
    }
}

fn parse_piece_checksums_option(
    options: &Map<String, Value>,
) -> Result<Option<super::hasher::PieceChecksums>, String> {
    match options.get("piece-checksums").and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => super::hasher::PieceChecksums::parse(s.trim()).map(Some),
        _ => Ok(None),
    }
}

pub(crate) fn verify_whole_file(
    path: &Path,
    expected: &super::hasher::WholeChecksum,
) -> Result<(), String> {
    use std::io::Read;
    let mut f = fs::File::open(path).map_err(|e| format!("open for verify: {e}"))?;
    let mut hasher = super::hasher::Hasher::new(expected.algo);
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read for verify: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let got = hasher.finalize_hex();
    if expected.matches(&got) {
        Ok(())
    } else {
        Err(format!(
            "checksum mismatch ({}): expected {}, got {}",
            expected.algo.name(),
            expected.hex,
            got
        ))
    }
}

pub(crate) fn verify_piece_checksums(
    path: &Path,
    content_length: u64,
    expected: &super::hasher::PieceChecksums,
) -> Result<(), String> {
    use std::io::Read;
    let expected_count = content_length.div_ceil(PIECE_SIZE) as usize;
    if expected.hexes.len() != expected_count {
        return Err(format!(
            "piece-checksums count mismatch: got {} hashes for {} pieces",
            expected.hexes.len(),
            expected_count
        ));
    }
    let mut f = fs::File::open(path).map_err(|e| format!("open for verify: {e}"))?;
    let piece_size = PIECE_SIZE as usize;
    let mut buf = vec![0u8; piece_size];
    for (i, want) in expected.hexes.iter().enumerate() {
        let offset = i as u64 * PIECE_SIZE;
        let remaining = content_length.saturating_sub(offset) as usize;
        let take = remaining.min(piece_size);
        f.read_exact(&mut buf[..take])
            .map_err(|e| format!("read piece {i}: {e}"))?;
        let mut hasher = super::hasher::Hasher::new(expected.algo);
        hasher.update(&buf[..take]);
        let got = hasher.finalize_hex();
        if !want.eq_ignore_ascii_case(&got) {
            return Err(format!(
                "piece {} checksum mismatch ({}): expected {}, got {}",
                i,
                expected.algo.name(),
                want,
                got
            ));
        }
    }
    Ok(())
}

pub(crate) fn verify_pieces_and_whole(
    path: &Path,
    content_length: u64,
    piece_expected: &super::hasher::PieceChecksums,
    whole_expected: &super::hasher::WholeChecksum,
) -> Result<(), String> {
    use std::io::Read;
    let expected_count = content_length.div_ceil(PIECE_SIZE) as usize;
    if piece_expected.hexes.len() != expected_count {
        return Err(format!(
            "piece-checksums count mismatch: got {} hashes for {} pieces",
            piece_expected.hexes.len(),
            expected_count
        ));
    }
    let mut f = fs::File::open(path).map_err(|e| format!("open for verify: {e}"))?;
    let piece_size = PIECE_SIZE as usize;
    let mut buf = vec![0u8; piece_size];
    let mut whole_hasher = super::hasher::Hasher::new(whole_expected.algo);
    for (i, want) in piece_expected.hexes.iter().enumerate() {
        let offset = i as u64 * PIECE_SIZE;
        let remaining = content_length.saturating_sub(offset) as usize;
        let take = remaining.min(piece_size);
        f.read_exact(&mut buf[..take])
            .map_err(|e| format!("read piece {i}: {e}"))?;
        whole_hasher.update(&buf[..take]);
        let mut hasher = super::hasher::Hasher::new(piece_expected.algo);
        hasher.update(&buf[..take]);
        let got = hasher.finalize_hex();
        if !want.eq_ignore_ascii_case(&got) {
            return Err(format!(
                "piece {} checksum mismatch ({}): expected {}, got {}",
                i,
                piece_expected.algo.name(),
                want,
                got
            ));
        }
    }
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read for verify: {e}"))?;
        if n == 0 {
            break;
        }
        whole_hasher.update(&buf[..n]);
    }
    let got = whole_hasher.finalize_hex();
    if whole_expected.matches(&got) {
        Ok(())
    } else {
        Err(format!(
            "checksum mismatch ({}): expected {}, got {}",
            whole_expected.algo.name(),
            whole_expected.hex,
            got
        ))
    }
}

pub(crate) fn verify_output(
    path: &Path,
    content_length: u64,
    piece_checksums: &Option<super::hasher::PieceChecksums>,
    whole_checksum: &Option<super::hasher::WholeChecksum>,
) -> Result<(), String> {
    if let (Some(piece_expected), Some(whole_expected)) = (piece_checksums, whole_checksum) {
        if let Err(e) =
            verify_pieces_and_whole(path, content_length, piece_expected, whole_expected)
        {
            eprintln!("integrity check failed, deleting output: {e}");
            let _ = fs::remove_file(path);
            return Err(e);
        }
        return Ok(());
    }
    if let Some(expected) = piece_checksums {
        if let Err(e) = verify_piece_checksums(path, content_length, expected) {
            eprintln!("piece checksum failed, deleting output: {e}");
            let _ = fs::remove_file(path);
            return Err(e);
        }
    }
    if let Some(expected) = whole_checksum {
        if let Err(e) = verify_whole_file(path, expected) {
            eprintln!("integrity check failed, deleting output: {e}");
            let _ = fs::remove_file(path);
            return Err(e);
        }
    }
    Ok(())
}

pub(crate) fn verify_checksum_option(
    path: &Path,
    options: &Map<String, Value>,
) -> Result<(), String> {
    let whole_checksum = parse_whole_checksum_option(options)?;
    verify_output(path, 0, &None, &whole_checksum)
}

// ---------------------------------------------------------------------------
// 多分片主循环：1:1 移植自 Risuko 上游 `engine/http.rs`（`run_multi_chunk` 2669–3030、
// `run_speed_tracker` 4252–4313、`finalize_download` 4316–4340、`util::dedup_path`）。
// 差异：异步任务换为标准线程；`verify_output`（依赖尚未移植的 `hasher` 模块）
// 暂未接入，预留调用点。
// ---------------------------------------------------------------------------

const META_SAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
const RECLAIM_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
const STALE_PART_REMOVED: &str = "stale partial file removed";

/// 阻塞版 `run_speed_tracker`：每 250ms 采样已下载字节，更新 EMA 速度并驱动
/// `StallWatchdog`（低于阈值持续超时即置位并取消任务）。
pub(crate) fn run_speed_tracker(
    completed: std::sync::Arc<AtomicU64>,
    speed: std::sync::Arc<AtomicU64>,
    total: std::sync::Arc<AtomicU64>,
    cancel_token: super::mirror::CancelToken,
    stall: StallWatchdog,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let started_at = std::time::Instant::now();
    let mut last_bytes = completed.load(Ordering::Relaxed);
    let mut last_time = started_at;
    let mut ema = super::limits::SpeedEma::new();

    let mut below_since: Option<std::time::Instant> = None;
    let watchdog_active = stall.lowest_speed > 0;
    let unknown_len_grace = stall.timeout;

    loop {
        std::thread::sleep(std::time::Duration::from_millis(250));
        if stop.load(Ordering::Acquire) || cancel_token.is_cancelled() {
            break;
        }

        let now = std::time::Instant::now();
        let elapsed = now.duration_since(last_time).as_secs_f64();
        let current = completed.load(Ordering::Relaxed);

        if elapsed >= super::limits::MIN_EMA_SAMPLE_SECS {
            let delta = current.saturating_sub(last_bytes);
            speed.store(ema.update(delta, elapsed), Ordering::Relaxed);
            last_bytes = current;
            last_time = now;
        }

        let t = total.load(Ordering::Relaxed);
        let armed =
            watchdog_active && (t > 0 || now.duration_since(started_at) >= unknown_len_grace);
        if armed {
            if ema.get() < stall.lowest_speed {
                let started = below_since.get_or_insert(now);
                if now.duration_since(*started) >= stall.timeout {
                    eprintln!(
                        "Download stalled: EMA {} B/s below {} B/s for {}s",
                        ema.get(),
                        stall.lowest_speed,
                        stall.timeout.as_secs(),
                    );
                    stall.flag.store(true, Ordering::Release);
                    cancel_token.cancel();
                    break;
                }
            } else {
                below_since = None;
            }
        }

        if t > 0 && current >= t {
            break;
        }
    }
}

/// 1:1 移植自上游 `engine/util.rs::dedup_path`：重名时追加 `.1`、`.2`…
pub(crate) fn dedup_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    for n in 1u32.. {
        let numbered = if ext.is_empty() {
            format!("{stem}.{n}")
        } else {
            format!("{stem}.{n}{ext}")
        };
        let path = dir.join(&numbered);
        if !path.exists() {
            return path;
        }
    }
    candidate
}

/// 1:1 移植自上游 `finalize_download`：去掉 `.part` 后缀，必要时自动改名，落最终文件。
pub(crate) fn finalize_download(
    part_path: &Path,
    filename: &str,
    dir_path: &Path,
    auto_rename: bool,
) -> Result<PathBuf, String> {
    let final_name = if let Some(stripped) = filename.strip_suffix(PART_SUFFIX) {
        stripped.to_string()
    } else {
        filename.to_string()
    };
    let final_path = if auto_rename {
        dedup_path(dir_path, &final_name)
    } else {
        dir_path.join(&final_name)
    };
    eprintln!(
        "finalize_download: part_path={part_path:?}, filename={filename:?}, final_path={final_path:?}"
    );
    if part_path != final_path {
        fs::rename(part_path, &final_path).map_err(|e| format!("Failed to rename: {e}"))?;
    }
    Ok(final_path)
}

/// 阻塞版 `run_multi_chunk`：续传元数据 → 建分片队列 → 预分配 → 启动速度/保存/
/// 均衡线程 → 多 worker 并行 → 汇总错误/停滞/变更 → fsync → 定稿改名。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_multi_chunk(
    client: &reqwest::blocking::Client,
    uris: &[String],
    strategy: super::uri_selector::Strategy,
    max_conn_per_server: usize,
    part_path: &Path,
    content_length: u64,
    split: usize,
    mirror_headers: &[HeaderMap],
    total: std::sync::Arc<AtomicU64>,
    completed: std::sync::Arc<AtomicU64>,
    speed: std::sync::Arc<AtomicU64>,
    cancel_token: super::mirror::CancelToken,
    filename: &str,
    dir_path: &Path,
    throttle: super::limits::Throttle,
    expected_etag: Option<String>,
    expected_last_modified: Option<String>,
    validator_origin: Option<String>,
    chunk_completed: &[std::sync::Arc<AtomicU64>],
    stall: StallWatchdog,
    falloc_mode: super::falloc::Mode,
    max_retries: u32,
    auto_rename: bool,
    idle_timeout: Option<std::time::Duration>,
    probed_url: Option<(String, String)>,
    integrity: (
        &Option<super::hasher::PieceChecksums>,
        &Option<super::hasher::WholeChecksum>,
    ),
    tracker: &super::mirror::MirrorTracker,
) -> Result<PathBuf, String> {
    use std::sync::atomic::AtomicBool;

    total.store(content_length, Ordering::Relaxed);

    let resumed_meta = load_piece_meta(
        part_path,
        content_length,
        &expected_etag,
        &expected_last_modified,
        &validator_origin,
    );
    let (meta_etag, meta_last_modified, meta_origin) = match &resumed_meta {
        Some(meta) if meta.validated_elsewhere(&validator_origin) => (
            meta.etag.clone(),
            meta.last_modified.clone(),
            meta.origin.clone(),
        ),
        _ => (
            expected_etag.clone(),
            expected_last_modified.clone(),
            validator_origin,
        ),
    };
    let piece_size = resumed_meta
        .as_ref()
        .map(|m| u64::from(m.piece_size))
        .unwrap_or_else(|| choose_piece_size(content_length, split));
    let queue = std::sync::Arc::new(PieceQueue::with_piece_size(content_length, piece_size));
    eprintln!(
        "Multi-piece download: {} pieces ({} KiB each), {} workers, {} bytes total",
        queue.pieces.len(),
        piece_size / 1024,
        split,
        content_length
    );

    if let Some(meta) = resumed_meta {
        let mut total_resumed: u64 = 0;
        for pp in &meta.pieces {
            if let Some(p) = queue.pieces.get(pp.i as usize) {
                let c = std::cmp::min(pp.c, p.length);
                p.completed.store(c, Ordering::Relaxed);
                total_resumed += c as u64;
                if c == p.length {
                    queue.complete(pp.i as usize);
                }
            }
        }
        completed.store(total_resumed, Ordering::Relaxed);
        eprintln!("Resuming multi-piece download: {total_resumed}/{content_length} bytes");
    }

    let file = {
        let f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(part_path)
            .map_err(|e| format!("Failed to create file: {e}"))?;
        truncate_oversized_part(&f, content_length)
            .map_err(|e| format!("Failed to prepare file: {e}"))?;
        super::falloc::allocate(&f, content_length, falloc_mode)
            .map_err(|e| format!("Failed to pre-allocate file: {e}"))?;
        std::sync::Arc::new(f)
    };
    {
        let meta = snapshot_piece_meta(
            &queue,
            content_length,
            &meta_etag,
            &meta_last_modified,
            &meta_origin,
        );
        write_piece_meta(part_path, &meta);
    }

    // 速度采样 + 停滞看门狗线程
    let speed_cancel = cancel_token.clone();
    let speed_completed = std::sync::Arc::clone(&completed);
    let speed_val = std::sync::Arc::clone(&speed);
    let speed_total = std::sync::Arc::clone(&total);
    let speed_stall = stall.clone();
    let speed_stop = std::sync::Arc::new(AtomicBool::new(false));
    let speed_stop_t = std::sync::Arc::clone(&speed_stop);
    let speed_thread = std::thread::spawn(move || {
        run_speed_tracker(
            speed_completed,
            speed_val,
            speed_total,
            speed_cancel,
            speed_stall,
            speed_stop_t,
        );
    });

    // 每 10 秒落盘一次 `.chunk-meta` 快照
    let save_stop = std::sync::Arc::new(AtomicBool::new(false));
    let save_stop_t = std::sync::Arc::clone(&save_stop);
    let save_part = part_path.to_path_buf();
    let save_file = std::sync::Arc::clone(&file);
    let save_queue = std::sync::Arc::clone(&queue);
    let save_etag = meta_etag.clone();
    let save_lm = meta_last_modified.clone();
    let save_origin = meta_origin.clone();
    let save_cancel = cancel_token.clone();
    let save_completed = std::sync::Arc::clone(&completed);
    let save_thread = std::thread::spawn(move || {
        let mut last_saved = save_completed.load(Ordering::Relaxed);
        let tick = std::time::Duration::from_millis(100);
        let mut waited = std::time::Duration::ZERO;
        loop {
            std::thread::sleep(tick);
            if save_stop_t.load(Ordering::Acquire) || save_cancel.is_cancelled() {
                break;
            }
            waited += tick;
            if waited < META_SAVE_INTERVAL {
                continue;
            }
            waited = std::time::Duration::ZERO;
            let now = save_completed.load(Ordering::Relaxed);
            if now == last_saved {
                continue;
            }
            last_saved = now;
            let meta = snapshot_piece_meta(
                &save_queue,
                content_length,
                &save_etag,
                &save_lm,
                &save_origin,
            );
            if save_file.sync_data().is_err() {
                continue;
            }
            write_piece_meta(&save_part, &meta);
        }
    });

    let multi_mirror = uris.len() > 1;
    let pool = std::sync::Arc::new(super::mirror::MirrorPool::new(
        uris.to_vec(),
        strategy,
        max_conn_per_server,
        probed_url,
    ));
    let worker_token = cancel_token.child_token();
    let _tracked = tracker.attach(std::sync::Arc::clone(&pool));
    let mirror_headers_arc = std::sync::Arc::new(mirror_headers.to_vec());
    let piece_etag = if multi_mirror {
        None
    } else {
        expected_etag.clone()
    };
    let piece_last_modified = if multi_mirror {
        None
    } else {
        expected_last_modified.clone()
    };
    let expected_total = Some(content_length);
    let effective_workers = split
        .min(max_conn_per_server.saturating_mul(pool.distinct_endpoints()))
        .max(1);

    // 慢镜像均衡线程（仅多 endpoint 且非 Inorder 策略时启用）
    let balancer_stop = std::sync::Arc::new(AtomicBool::new(false));
    let balancer = if pool.rebalance_enabled() {
        let stop = std::sync::Arc::clone(&balancer_stop);
        let pool = std::sync::Arc::clone(&pool);
        Some(std::thread::spawn(move || loop {
            std::thread::sleep(RECLAIM_CHECK_INTERVAL);
            if stop.load(Ordering::Acquire) {
                break;
            }
            pool.rebalance_tick();
        }))
    } else {
        None
    };

    let mut workers = Vec::new();
    for w in 0..effective_workers {
        let client = client.clone();
        let pool = std::sync::Arc::clone(&pool);
        let mirror_headers = std::sync::Arc::clone(&mirror_headers_arc);
        let file = std::sync::Arc::clone(&file);
        let queue = std::sync::Arc::clone(&queue);
        let completed = std::sync::Arc::clone(&completed);
        let cancel_token = worker_token.clone();
        let throttle = throttle.clone();
        let etag = piece_etag.clone();
        let lm = piece_last_modified.clone();
        let wc = chunk_completed.get(w).cloned();
        workers.push(std::thread::spawn(move || {
            piece_worker(
                w,
                &client,
                pool,
                &mirror_headers,
                file,
                queue,
                completed,
                cancel_token,
                throttle,
                etag,
                lm,
                expected_total,
                wc,
                max_retries,
                idle_timeout,
            )
        }));
    }

    let mut errors = Vec::new();
    for handle in workers {
        match handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => errors.push(e),
            Err(_) => errors.push("Worker task panicked".to_string()),
        }
    }

    // 先停均衡线程，再停保存线程，保证不会在删除 `.chunk-meta` 后还有写盘
    balancer_stop.store(true, Ordering::Release);
    if let Some(balancer) = balancer {
        let _ = balancer.join();
    }
    speed_stop.store(true, Ordering::Release);
    save_stop.store(true, Ordering::Release);
    let _ = save_thread.join();
    let _ = speed_thread.join();
    speed.store(0, Ordering::Relaxed);

    if pool.is_changed() {
        let _ = fs::remove_file(part_path);
        delete_chunk_meta(part_path);
        return Err(format!(
            "Download will retry: {STALE_PART_REMOVED} (server file changed)"
        ));
    }

    if stall.flag.load(Ordering::Acquire) {
        let meta = snapshot_piece_meta(
            &queue,
            content_length,
            &meta_etag,
            &meta_last_modified,
            &meta_origin,
        );
        if file.sync_data().is_ok() {
            write_piece_meta(part_path, &meta);
        }
        return Err(format!(
            "Download stalled: speed below {} B/s for {}s",
            stall.lowest_speed,
            stall.timeout.as_secs(),
        ));
    }

    if !errors.is_empty() {
        let meta = snapshot_piece_meta(
            &queue,
            content_length,
            &meta_etag,
            &meta_last_modified,
            &meta_origin,
        );
        if file.sync_data().is_ok() {
            write_piece_meta(part_path, &meta);
        }

        if errors.iter().all(|e| e.contains("cancelled")) {
            return Err("Download cancelled".to_string());
        }
        if !queue.is_finished() {
            let real_errors: Vec<&String> =
                errors.iter().filter(|e| !e.contains("cancelled")).collect();
            if !real_errors.is_empty() {
                return Err(real_errors
                    .iter()
                    .map(|e| e.as_str())
                    .collect::<Vec<_>>()
                    .join("; "));
            }
        }
    }

    // 先 fsync 再删侧车；失败则中止让侧车保留
    if let Err(e) = file.sync_data() {
        return Err(format!("fsync before rename failed: {e}"));
    }
    if let Err(e) = verify_output(part_path, content_length, integrity.0, integrity.1) {
        delete_chunk_meta(part_path);
        return Err(e);
    }
    eprintln!("run_multi_chunk finalizing: part_path={part_path:?}, filename={filename:?}");
    let path = finalize_download(part_path, filename, dir_path, auto_rename)?;
    delete_chunk_meta(part_path);
    Ok(path)
}

// ---------------------------------------------------------------------------
// 请求头构建 + Basic 认证头：1:1 移植自上游 `engine/http.rs`
// （`build_headers` 982–1041、`insert_basic_auth` 1107–1117）。
// 差异：`base64::engine::general_purpose::STANDARD.encode` → `super::proxy::base64_encode`。
// ---------------------------------------------------------------------------

pub(crate) fn build_headers(options: &Map<String, Value>) -> HeaderMap {
    use reqwest::header::{HeaderName, HeaderValue, COOKIE, REFERER, USER_AGENT};

    let mut headers = HeaderMap::new();

    if let Some(header_val) = options.get("header") {
        let lines: Vec<&str> = if let Some(s) = header_val.as_str() {
            s.split('\n').collect()
        } else if let Some(arr) = header_val.as_array() {
            arr.iter().filter_map(|v| v.as_str()).collect()
        } else {
            Vec::new()
        };
        for h in lines {
            let trimmed = h.trim();
            if let Some(colon) = trimmed.find(':') {
                let name = trimmed[..colon].trim();
                let value = trimmed[colon + 1..].trim();
                if let (Ok(n), Ok(v)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(value),
                ) {
                    headers.insert(n, v);
                }
            }
        }
    }

    if let Some(referer) = options
        .get("referer")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if let Ok(v) = HeaderValue::from_str(referer) {
            headers.insert(REFERER, v);
        }
    }

    if !headers.contains_key(USER_AGENT) {
        if let Some(user_agent) = options
            .get("user-agent")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            if let Ok(v) = HeaderValue::from_str(user_agent) {
                headers.insert(USER_AGENT, v);
            }
        }
    }

    if let Some(cookie) = options
        .get("cookie")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if let Ok(v) = HeaderValue::from_str(cookie) {
            headers.insert(COOKIE, v);
        }
    }

    headers
}

pub(crate) fn insert_basic_auth(headers: &mut HeaderMap, user: &str, pass: &str) -> bool {
    use reqwest::header::{HeaderValue, AUTHORIZATION};
    let encoded = super::proxy::base64_encode(format!("{user}:{pass}").as_bytes());
    match HeaderValue::from_str(&format!("Basic {encoded}")) {
        Ok(value) => {
            headers.insert(AUTHORIZATION, value);
            true
        }
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// 客户端构建 + Cookie 文件加载 + Range 探测：1:1 移植自上游 `engine/http.rs`
// （`build_client` 895–953、`load_cookie_jar` 955–980、`same_origin` 2025–2035、
//  `cross_origin_headers` 2037–2048、`probe_range_support` 2050–2160、
//  `log_cloudflare_diagnostic` 1868–1944）。
// 差异：
// - `risuko_http::Client/Proxy/redirect::Policy` → `reqwest::blocking::Client/reqwest::Proxy`；
// - `risuko_http::NoProxy` 挂在 `reqwest::Proxy::no_proxy(Some(reqwest::NoProxy::from_string(..)))`；
// - 阻塞响应无 `bytes_limited`，改 `read_body_prefix_blocking(resp, 1024)`；`drain_response_body` 改
//   `drain_blocking_response`；
// - `client.jar_cookies` 在 blocking 客户端不可见，Cloudflare 诊断只统计手写 `Cookie` 头；
// - `tracing::debug!|info!|warn!` → `eprintln!`。
// ---------------------------------------------------------------------------

pub(crate) fn build_client(
    options: &Map<String, Value>,
    decompress: bool,
    http1_only: bool,
    cookie_jar: Option<std::sync::Arc<super::cookies::Jar>>,
) -> Result<reqwest::blocking::Client, String> {
    let ua = options
        .get("user-agent")
        .and_then(|v| v.as_str())
        .unwrap_or("Mozilla/5.0");

    let connect_timeout =
        parse_duration_secs_option(options.get("connect-timeout"), DEFAULT_CONNECT_TIMEOUT_SECS);

    let mut builder = reqwest::blocking::Client::builder()
        .user_agent(ua)
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(connect_timeout)
        .tcp_nodelay(true)
        .tcp_keepalive(std::time::Duration::from_secs(60))
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .pool_max_idle_per_host(64);

    if http1_only {
        builder = builder.http1_only();
    }

    if decompress {
        builder = builder.gzip(true).deflate(true);
    }

    let no_proxy_raw = options
        .get("no-proxy")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let no_proxy = no_proxy_raw.and_then(reqwest::NoProxy::from_string);

    if let Some(proxy_url) = options
        .get("all-proxy")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut proxy =
            reqwest::Proxy::all(proxy_url).map_err(|e| format!("Invalid configured proxy: {e}"))?;
        if let Some(matcher) = no_proxy.clone() {
            proxy = proxy.no_proxy(Some(matcher));
        }
        builder = builder.proxy(proxy);
    }

    if let Some(jar) = cookie_jar {
        builder = builder.cookie_provider(jar);
    }

    builder
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))
}

pub(crate) fn load_cookie_jar(
    options: &Map<String, Value>,
) -> Option<std::sync::Arc<super::cookies::Jar>> {
    let cookies_path = options
        .get("load-cookies")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;
    let f = match std::fs::File::open(cookies_path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Failed to open cookie file {cookies_path}: {e}");
            return None;
        }
    };
    let jar = std::sync::Arc::new(super::cookies::Jar::new());
    match jar.load_netscape(f) {
        Ok(n) => {
            eprintln!("Loaded {n} cookies from {cookies_path}");
            Some(jar)
        }
        Err(e) => {
            eprintln!("Failed to parse cookie file {cookies_path}: {e}");
            None
        }
    }
}

pub(crate) fn same_origin(a: &str, b: &str) -> bool {
    match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            a.scheme() == b.scheme()
                && a.host_str().map(str::to_ascii_lowercase)
                    == b.host_str().map(str::to_ascii_lowercase)
                && a.port_or_known_default() == b.port_or_known_default()
        }
        _ => false,
    }
}

pub(crate) fn cross_origin_headers(headers: &HeaderMap) -> HeaderMap {
    use reqwest::header::{REFERER, USER_AGENT};
    let mut out = HeaderMap::new();
    for name in [USER_AGENT, REFERER] {
        if let Some(v) = headers.get(&name) {
            out.insert(name, v.clone());
        }
    }
    out
}

pub(crate) fn log_cloudflare_diagnostic(
    _client: &reqwest::blocking::Client,
    req_headers: &HeaderMap,
    resp_headers: &HeaderMap,
    uri: &str,
) {
    use reqwest::header::{COOKIE, USER_AGENT};

    let sanitized_uri = match reqwest::Url::parse(uri) {
        Ok(mut u) => {
            u.set_query(None);
            u.set_fragment(None);
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.to_string()
        }
        Err(_) => {
            let mut s = uri;
            if let Some(pos) = s.find('?') {
                s = &s[..pos];
            }
            if let Some(pos) = s.find('#') {
                s = &s[..pos];
            }
            s.to_string()
        }
    };

    let effective_cookie = req_headers
        .get(COOKIE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let (cookie_names, cookie_len, has_cf_clearance) = match effective_cookie {
        Some(raw) => {
            let names: Vec<&str> = raw
                .split(';')
                .filter_map(|kv| kv.split('=').next())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let has_clearance = names.iter().any(|n| n.eq_ignore_ascii_case("cf_clearance"));
            (names.join(","), raw.len(), has_clearance)
        }
        None => ("<none>".to_string(), 0, false),
    };

    let sent_ua = req_headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("<client-level>");

    let resp_str = |name: &str| -> String {
        resp_headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("<absent>")
            .to_string()
    };

    eprintln!(
        "cloudflare-diagnostic uri={sanitized_uri} \
         sent[cf_clearance={has_cf_clearance} cookie_names={cookie_names} \
         cookie_len={cookie_len} req_ua={sent_ua}] \
         resp[cf-ray={} cf-mitigated={} cf-cache-status={} server={}]",
        resp_str("cf-ray"),
        resp_str("cf-mitigated"),
        resp_str("cf-cache-status"),
        resp_str("server"),
    );
}

pub(crate) fn probe_range_support(
    client: &reqwest::blocking::Client,
    uri: &str,
    headers: &HeaderMap,
) -> Result<ProbeResult, String> {
    use reqwest::header::{
        ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG,
        LAST_MODIFIED, RANGE, TRANSFER_ENCODING,
    };

    let mut resp = client
        .get(uri)
        .headers(headers.clone())
        .header(RANGE, "bytes=0-0")
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .map_err(|e| format!("Range probe request failed: {e}"))?;

    let status = resp.status().as_u16();

    if looks_like_cloudflare_block(resp.headers(), status) {
        log_cloudflare_diagnostic(client, headers, resp.headers(), uri);
        let err = cloudflare_error(uri, status);
        drain_blocking_response(&mut resp);
        return Err(err);
    }

    if status >= 400 {
        drain_blocking_response(&mut resp);
        return Err(format!("Range probe HTTP error: {status}"));
    }

    eprintln!(
        "Range probe: uri={uri}, status={status}, accept-ranges={:?}, content-range={:?}, \
         content-length={:?}, content-encoding={:?}",
        resp.headers().get(ACCEPT_RANGES),
        resp.headers().get(CONTENT_RANGE),
        resp.headers().get(CONTENT_LENGTH),
        resp.headers().get(CONTENT_ENCODING),
    );

    let etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let last_modified = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let suggested_filename = filename_from_content_disposition(resp.headers());
    let content_type = content_type_from_headers(resp.headers());

    let no_range = ProbeResult {
        content_length: 0,
        etag: etag.clone(),
        last_modified: last_modified.clone(),
        suggested_filename: suggested_filename.clone(),
        content_type: content_type.clone(),
        range_supported: false,
        final_url: None,
    };

    let content_encoding = resp
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !content_encoding.is_empty() && !content_encoding.eq_ignore_ascii_case("identity") {
        eprintln!(
            "Range probe: Content-Encoding={content_encoding}; falling back to single connection"
        );
        return Ok(no_range);
    }
    let transfer_encoding = resp
        .headers()
        .get(TRANSFER_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if transfer_encoding
        .split(',')
        .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
    {
        eprintln!("Range probe: Transfer-Encoding=chunked; falling back to single connection");
        return Ok(no_range);
    }

    if status == 206 {
        let total = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            .and_then(|cr| cr.total);
        if let Some(total) = total {
            let final_url = Some(resp.url().to_string());
            if resp.content_length().is_some_and(|n| n <= 1024) {
                let _ = read_body_prefix_blocking(&mut resp, 1024);
            }
            return Ok(ProbeResult {
                content_length: total,
                etag,
                last_modified,
                suggested_filename,
                content_type,
                range_supported: true,
                final_url,
            });
        }
        return Ok(no_range);
    }

    Ok(no_range)
}

// ---------------------------------------------------------------------------
// 按 URI 生成请求头：1:1 移植自上游 `engine/http.rs`
// （`COOKIE_*_OPTION`/`primary_uri`/`is_https_uri` 1130–1141、`static_headers_for_uri` 1143–1197、
//  `headers_for_uri` 1199–1204、`build_mirror_headers` 1119–1128、`effective_cookies_have_name` 1852–1866）。
// 差异：
// - `effective_cookies_have_name` 的 `client.jar_cookies(&u)` 在 reqwest blocking 不可见，
//   改为直接传入已加载的 `Option<Arc<cookies::Jar>>`；
// - `apply_netrc_auth` 的 `super::netrc::Netrc` 已随本批落地；
// - `json_bool` 用 `super::options::json_bool`。
// ---------------------------------------------------------------------------

pub(crate) const COOKIE_HOST_OPTION: &str = "risuko-cookie-host";
pub(crate) const COOKIE_HTTP_OPTION: &str = "risuko-cookie-http";
pub(crate) const COOKIE_MIRRORS_OPTION: &str = "risuko-cookie-mirrors";

pub(crate) fn primary_uri<'a>(all_uris: &'a [String], fallback: &'a str) -> &'a str {
    all_uris.first().map_or(fallback, String::as_str)
}

pub(crate) fn is_https_uri(uri: &str) -> bool {
    uri.split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
}

pub(crate) fn static_headers_for_uri(
    base_headers: &HeaderMap,
    uri: &str,
    primary: &str,
    options: &Map<String, Value>,
) -> HeaderMap {
    use super::options::json_bool;
    use reqwest::header::{HeaderValue, AUTHORIZATION, COOKIE};

    let mut headers = base_headers.clone();
    let shared_auth = options
        .get("send-auth-to-all-mirrors")
        .and_then(json_bool)
        .unwrap_or(false);
    if uri != primary && !same_origin(uri, primary) && !(shared_auth && is_https_uri(uri)) {
        headers.remove(AUTHORIZATION);
    }
    if let Some(mirrors) = options
        .get(COOKIE_MIRRORS_OPTION)
        .and_then(Value::as_object)
    {
        if let Some(cookie_str) = mirrors.get(uri).and_then(Value::as_str) {
            match HeaderValue::from_str(cookie_str) {
                Ok(value) if !cookie_str.is_empty() => {
                    headers.insert(COOKIE, value);
                }
                _ => {
                    headers.remove(COOKIE);
                }
            }
            return headers;
        }
    }
    if let Some(scope) = options.get(COOKIE_HOST_OPTION).and_then(Value::as_str) {
        let in_scope = super::cookie_store::host_of(uri)
            .is_some_and(|host| super::cookie_store::host_matches(&host, scope));
        if !in_scope {
            headers.remove(COOKIE);
        } else if !is_https_uri(uri) {
            if let Some(plain) = options.get(COOKIE_HTTP_OPTION).and_then(Value::as_str) {
                match HeaderValue::from_str(plain) {
                    Ok(value) if !plain.is_empty() => {
                        headers.insert(COOKIE, value);
                    }
                    _ => {
                        headers.remove(COOKIE);
                    }
                }
            }
        }
    }
    headers
}

pub(crate) fn headers_for_uri(
    base_headers: &HeaderMap,
    uri: &str,
    primary: &str,
    options: &Map<String, Value>,
) -> HeaderMap {
    let mut headers = static_headers_for_uri(base_headers, uri, primary, options);
    apply_netrc_auth(&mut headers, uri, options);
    headers
}

pub(crate) fn apply_netrc_auth(headers: &mut HeaderMap, uri: &str, options: &Map<String, Value>) {
    apply_netrc_auth_with(headers, uri, options, |path| {
        super::netrc::Netrc::from_path(path)
            .ok()
            .map(std::sync::Arc::new)
    });
}

pub(crate) fn apply_netrc_auth_with<F>(
    headers: &mut HeaderMap,
    uri: &str,
    options: &Map<String, Value>,
    load_netrc: F,
) where
    F: FnOnce(&std::path::Path) -> Option<std::sync::Arc<super::netrc::Netrc>>,
{
    use super::options::json_bool;
    use reqwest::header::AUTHORIZATION;

    if headers.contains_key(AUTHORIZATION) {
        return;
    }
    if options.get("no-netrc").and_then(json_bool).unwrap_or(false)
        || options
            .get("risuko-rpc-untrusted")
            .and_then(json_bool)
            .unwrap_or(false)
    {
        return;
    }
    let parsed = match reqwest::Url::parse(uri) {
        Ok(u) => u,
        Err(_) => return,
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let user = super::proxy::percent_decode_str(parsed.username());
        let pass = super::proxy::percent_decode_str(parsed.password().unwrap_or_default());
        insert_basic_auth(headers, &user, &pass);
        return;
    }
    let host = match parsed.host_str() {
        Some(h) => h.to_ascii_lowercase(),
        None => return,
    };
    let path = options
        .get("netrc-path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(super::netrc::default_netrc_path);
    let Some(path) = path else { return };
    let Some(netrc) = load_netrc(&path) else {
        return;
    };
    let allow_default = parsed.scheme().eq_ignore_ascii_case("https");
    let Some(entry) = netrc.lookup_for_scheme(&host, allow_default) else {
        return;
    };
    let user = entry.login.as_deref().unwrap_or("");
    let pass = entry.password.as_deref().unwrap_or("");
    if user.is_empty() && pass.is_empty() {
        return;
    }
    if insert_basic_auth(headers, user, pass) {
        eprintln!("Applied netrc credentials for {host}");
    }
}

pub(crate) fn build_mirror_headers(
    all_uris: &[String],
    base_headers: &HeaderMap,
    options: &Map<String, Value>,
) -> Vec<HeaderMap> {
    all_uris
        .iter()
        .map(|u| headers_for_uri(base_headers, u, primary_uri(all_uris, u), options))
        .collect()
}

pub(crate) fn effective_cookies_have_name(
    cookie_jar: Option<&std::sync::Arc<super::cookies::Jar>>,
    headers: &HeaderMap,
    uri: &str,
    name: &str,
) -> bool {
    use reqwest::header::COOKIE;
    if headers.contains_key(COOKIE) {
        return headers_have_cookie_name(headers, name);
    }
    cookie_jar
        .and_then(|jar| {
            reqwest::Url::parse(uri)
                .ok()
                .and_then(|u| jar.cookies(&u))
                .and_then(|v| v.to_str().ok().map(|raw| cookie_header_has_name(raw, name)))
        })
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 单连接下载：1:1 移植自上游 `engine/http.rs`
// （`is_transient_single_error` 3832–3854、`run_single_download` 3856–4210、
//  `unsatisfied_range_total` 4212–4216、`verify_part` 4218–4235、`util::redact_url` 108–147）。
// 差异：
// - 异步 `.part` 流式读取换成阻塞 `Read` 循环（64 KiB 缓冲，每轮检查取消）；
// - `with_idle_timeout` 换为在请求上设置 `RequestBuilder::timeout(limit)`（reqwest blocking）；
// - `ChunkWriter` 独立写任务 → 同线程 `write_all_at` 顺序写 + `completed` 累加；
// - `run_speed_tracker` 用 `stop` 标志线程替代 `abort()`；
// - `tokio::task::spawn_blocking(resume_meta::save)` → 直接调用；
// - `tracing::*` → `eprintln!`；`super::util::redact_url` 随本批搬入。
// ---------------------------------------------------------------------------

pub(crate) fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim_start();
    if trimmed
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("ed2k:"))
    {
        return raw.to_string();
    }
    let Ok(url) = reqwest::Url::parse(raw) else {
        return "<unparsable url>".to_string();
    };
    if url.scheme() == "magnet" {
        let mut hash = None;
        let mut trackers = 0usize;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "xt" if hash.is_none() => hash = Some(value.into_owned()),
                "tr" => trackers += 1,
                _ => {}
            }
        }
        return format!(
            "magnet:?xt={} ({trackers} trackers)",
            hash.unwrap_or_default()
        );
    }
    if url.cannot_be_a_base() {
        return format!("{}:<redacted>", url.scheme());
    }
    let mut out = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        out.push(':');
        out.push_str(&port.to_string());
    }
    out.push_str(url.path());
    if url.query().is_some_and(|query| !query.is_empty()) {
        out.push_str("?<redacted>");
    }
    out
}

pub(crate) fn is_transient_single_error(e: &str, sole_source: bool) -> bool {
    if e.contains("cancelled")
        || e.contains(STALE_PART_REMOVED)
        || e.contains("Cloudflare")
        || e.contains("cloudflare")
        || e.contains("checksum")
        || e.contains("stalled")
    {
        return false;
    }
    if let Some((_, status)) = e.split_once("HTTP error: ") {
        return status.starts_with("412")
            || (sole_source
                && ["408", "425", "429", "500", "502", "503", "504"]
                    .iter()
                    .any(|code| status.starts_with(code)));
    }
    e.contains("Download failed:")
        || e.contains("Stream error")
        || e.contains("error reading a body")
        || e.contains("Writer task")
        || e.contains("connection")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_single_download(
    client: &reqwest::blocking::Client,
    uri: &str,
    part_path: &Path,
    headers: &HeaderMap,
    total: std::sync::Arc<AtomicU64>,
    completed: std::sync::Arc<AtomicU64>,
    speed: std::sync::Arc<AtomicU64>,
    cancel_token: super::mirror::CancelToken,
    filename: &str,
    dir_path: &Path,
    throttle: super::limits::Throttle,
    stall: StallWatchdog,
    filename_was_url_derived: bool,
    force_range: bool,
    auto_rename: bool,
    idle_timeout: Option<std::time::Duration>,
    integrity: (
        &Option<super::hasher::PieceChecksums>,
        &Option<super::hasher::WholeChecksum>,
    ),
) -> Result<(PathBuf, Option<String>), String> {
    use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};

    let existing_size = if part_path.exists() {
        fs::metadata(part_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    let saved = if existing_size > 0 {
        super::resume_meta::load(part_path)
    } else {
        None
    };

    completed.store(existing_size, Ordering::Relaxed);

    let mut req = client
        .get(uri)
        .headers(headers.clone())
        .header(ACCEPT_ENCODING, "identity");
    let mut sent_if_range = false;
    if existing_size > 0 {
        req = req.header(RANGE, format!("bytes={existing_size}-"));
        let validator = saved.as_ref().and_then(|meta| {
            meta.etag
                .as_deref()
                .filter(|tag| is_strong_etag(tag))
                .or(meta.last_modified.as_deref())
        });
        if let Some(validator) = validator {
            req = req.header(IF_RANGE, validator);
            sent_if_range = true;
        }
    } else if force_range {
        req = req.header(RANGE, "bytes=0-");
    }
    eprintln!(
        "Single download request: uri={uri}, existing={existing_size}, force_range={force_range}"
    );

    if let Some(limit) = idle_timeout {
        req = req.timeout(limit);
    }
    if cancel_token.is_cancelled() {
        return Err("Download cancelled".to_string());
    }
    let mut resp = req.send().map_err(|e| {
        if cancel_token.is_cancelled() {
            "Download cancelled".to_string()
        } else if e.is_timeout() {
            "Download failed: read timeout".to_string()
        } else {
            format!("Download failed: {e}")
        }
    })?;

    let status = resp.status().as_u16();

    if looks_like_cloudflare_block(resp.headers(), status) {
        log_cloudflare_diagnostic(client, headers, resp.headers(), uri);
        let err = cloudflare_error(uri, status);
        drain_blocking_response(&mut resp);
        return Err(err);
    }

    let current = super::resume_meta::ResumeMeta {
        etag: resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        last_modified: resp
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        ..Default::default()
    };
    let remote_changed = saved
        .as_ref()
        .is_some_and(|saved| saved.conflicts_with(&current));

    if status == 416
        && existing_size > 0
        && unsatisfied_range_total(resp.headers()) == Some(existing_size)
    {
        if remote_changed {
            eprintln!(
                "Got 416 for a complete .part, but the remote file changed since the partial \
                 was started; deleting stale .part"
            );
            drain_blocking_response(&mut resp);
            if let Err(e) = fs::remove_file(part_path) {
                return Err(format!("Failed to delete stale .part: {e}"));
            }
            super::resume_meta::delete(part_path);
            return Err(format!("Download will retry: {STALE_PART_REMOVED}"));
        }
        let last_modified = resp
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        drain_blocking_response(&mut resp);
        total.store(existing_size, Ordering::Relaxed);
        verify_part(part_path, integrity)?;
        let final_path = finalize_download(part_path, filename, dir_path, auto_rename)?;
        super::resume_meta::delete(part_path);
        return Ok((final_path, last_modified));
    }

    if status == 416 && existing_size > 0 {
        eprintln!("Got 416 with existing_size={existing_size}, deleting stale .part");
        if let Err(e) = fs::remove_file(part_path) {
            return Err(format!("Failed to delete stale .part: {e}"));
        }
        super::resume_meta::delete(part_path);
        return Err(format!("Download will retry: {STALE_PART_REMOVED}"));
    }

    if status >= 400 {
        let safe_headers = loggable_headers(resp.headers());
        let body = read_body_prefix_blocking(&mut resp, 512);
        let snippet = String::from_utf8_lossy(&body);
        eprintln!(
            "Single download got HTTP {status} for {}; force_range={force_range}",
            redact_url(uri)
        );
        eprintln!(
            "Single download HTTP {status} details: safe_headers=[{safe_headers}]; \
             body[..512]={snippet:?}"
        );
        if status == 412 && sent_if_range {
            eprintln!(
                "Server rejected the If-Range validator with 412; \
                 the next attempt resumes without one"
            );
            super::resume_meta::delete(part_path);
        }
        return Err(format!("HTTP error: {status}"));
    }

    let write_offset = if existing_size > 0 && status != 206 {
        eprintln!(
            "Server ignored Range resume request (status {status}, existing={existing_size}); \
             restarting download from scratch"
        );
        completed.store(0, Ordering::Relaxed);
        0
    } else if existing_size > 0 && status == 206 {
        let range_valid = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            .map(|cr| cr.start)
            == Some(existing_size);

        if !range_valid {
            eprintln!(
                "Server returned 206 with mismatched Content-Range (expected start={existing_size}); \
                 deleting stale .part and retrying"
            );
            drain_blocking_response(&mut resp);
            if let Err(e) = fs::remove_file(part_path) {
                return Err(format!("Failed to delete stale .part: {e}"));
            }
            super::resume_meta::delete(part_path);
            return Err(format!("Download will retry: {STALE_PART_REMOVED}"));
        }
        if remote_changed {
            eprintln!(
                "Server returned 206, but the remote file changed since the partial was started; \
                 deleting stale .part and retrying"
            );
            drain_blocking_response(&mut resp);
            if let Err(e) = fs::remove_file(part_path) {
                return Err(format!("Failed to delete stale .part: {e}"));
            }
            super::resume_meta::delete(part_path);
            return Err(format!("Download will retry: {STALE_PART_REMOVED}"));
        }
        existing_size
    } else {
        existing_size
    };

    let resp_last_modified = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let final_filename = if filename_was_url_derived {
        filename_from_content_disposition(resp.headers())
            .or_else(|| {
                filename_with_content_type_extension(
                    filename,
                    content_type_from_headers(resp.headers()).as_deref(),
                )
            })
            .unwrap_or_else(|| filename.to_string())
    } else {
        filename.to_string()
    };

    if let Some(cl) = resp.content_length() {
        if cl > 0 {
            total.store(write_offset + cl, Ordering::Relaxed);
        }
    }

    let file = {
        let f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(part_path)
            .map_err(|e| format!("Failed to open file: {e}"))?;
        if write_offset == 0 && existing_size > 0 {
            f.set_len(0)
                .map_err(|e| format!("Failed to truncate stale .part: {e}"))?;
        }
        std::sync::Arc::new(f)
    };
    if write_offset == 0 {
        super::resume_meta::save(part_path, &current);
    }

    let speed_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let speed_handle = {
        let speed_completed = std::sync::Arc::clone(&completed);
        let speed_val = std::sync::Arc::clone(&speed);
        let speed_total = std::sync::Arc::clone(&total);
        let speed_cancel = cancel_token.clone();
        let speed_stall = stall.clone();
        let stop = std::sync::Arc::clone(&speed_stop);
        std::thread::spawn(move || {
            run_speed_tracker(
                speed_completed,
                speed_val,
                speed_total,
                speed_cancel,
                speed_stall,
                stop,
            );
        })
    };

    let mut pos = write_offset;
    let mut buf = vec![0u8; 64 * 1024];
    let result: Result<(), String> = loop {
        if cancel_token.is_cancelled() {
            break Err("Download cancelled".to_string());
        }
        let n = match std::io::Read::read(&mut resp, &mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(format!("Download failed: {e}")),
        };
        throttle.acquire(n);
        if let Err(e) = write_all_at(&file, &buf[..n], pos) {
            break Err(format!("write failed: {e}"));
        }
        pos += n as u64;
        completed.fetch_add(n as u64, Ordering::Relaxed);
    };

    let result = match result {
        Ok(()) => file.sync_all().map_err(|e| format!("Sync failed: {e}")),
        Err(e) => Err(e),
    };

    speed_stop.store(true, Ordering::Release);
    let _ = speed_handle.join();
    speed.store(0, Ordering::Relaxed);

    if stall.flag.load(Ordering::Acquire) {
        return Err(format!(
            "Download stalled: speed below {} B/s for {}s",
            stall.lowest_speed,
            stall.timeout.as_secs(),
        ));
    }

    result?;
    verify_part(part_path, integrity)?;
    eprintln!(
        "run_single_download finalizing: part_path={part_path:?}, final_filename={final_filename:?}"
    );
    let final_path = finalize_download(part_path, &final_filename, dir_path, auto_rename)?;
    super::resume_meta::delete(part_path);
    Ok((final_path, resp_last_modified))
}

pub(crate) fn unsatisfied_range_total(headers: &HeaderMap) -> Option<u64> {
    use reqwest::header::CONTENT_RANGE;
    let v = headers.get(CONTENT_RANGE)?.to_str().ok()?.trim();
    let rest = v.strip_prefix("bytes")?.trim_start().strip_prefix("*/")?;
    rest.trim().parse().ok()
}

pub(crate) fn verify_part(
    part_path: &Path,
    integrity: (
        &Option<super::hasher::PieceChecksums>,
        &Option<super::hasher::WholeChecksum>,
    ),
) -> Result<(), String> {
    if integrity.0.is_none() && integrity.1.is_none() {
        return Ok(());
    }
    let len = match fs::metadata(part_path) {
        Ok(meta) => meta.len(),
        Err(e) => {
            let _ = fs::remove_file(part_path);
            return Err(format!("stat for verify: {e}"));
        }
    };
    verify_output(part_path, len, integrity.0, integrity.1)
}

// ---------------------------------------------------------------------------
// 单 URI 完整下载流程：1:1 移植自上游 `engine/http.rs`
// （`CHUNK_MAX_RETRIES` 26、`parse_size_option` 3565–3581、`run_single_uri_download` 1328–1785）。
// 差异：
// - 异步函数 → 阻塞版；`with_idle_timeout(probe_range_support)` 直接同步调用
//   （reqwest blocking 超时由客户端 connect_timeout 控制）；
// - `part_claim::claim_or_rename` 改阻塞版；`run_multi_chunk`/`run_single_download` 同步调用；
// - `cancellable_sleep(...,).await` → 阻塞 `cancellable_sleep`；
// - 陈旧 `.part` 重试的 `Box::pin(run_single_uri_download(...)).await` → 普通递归调用；
// - `tracing::*` → `eprintln!`；`risuko_util::sync::Mutex` → 本地 `super::mirror::Mutex`。
// ---------------------------------------------------------------------------

const CHUNK_MAX_RETRIES: u32 = 5;

pub(crate) fn is_http_scheme(uri: &str) -> bool {
    let lower = uri.get(..8).unwrap_or(uri).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

pub(crate) fn parse_size_option(value: Option<&Value>) -> Option<u64> {
    let v = value?;
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let s = v.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult): (&str, u64) = match s.as_bytes().last() {
        Some(b'K') | Some(b'k') => (&s[..s.len() - 1], 1024),
        Some(b'M') | Some(b'm') => (&s[..s.len() - 1], 1024 * 1024),
        Some(b'G') | Some(b'g') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mult)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_single_uri_download(
    uri: &str,
    all_uris: &[String],
    dir: &str,
    out: &str,
    options: &Map<String, Value>,
    total: std::sync::Arc<AtomicU64>,
    completed: std::sync::Arc<AtomicU64>,
    speed: std::sync::Arc<AtomicU64>,
    connections: std::sync::Arc<AtomicU32>,
    cancel_token: super::mirror::CancelToken,
    throttle: super::limits::Throttle,
    chunk_completed: Vec<std::sync::Arc<AtomicU64>>,
    adopted_filename: std::sync::Arc<super::mirror::Mutex<Option<String>>>,
    is_stale_retry: bool,
    tracker: &super::mirror::MirrorTracker,
) -> Result<PathBuf, String> {
    use super::options::json_bool;

    eprintln!(
        "Starting download: uri={}, dir={dir}, out={out}",
        redact_url(uri)
    );
    let dir_path = Path::new(dir);
    fs::create_dir_all(dir_path).map_err(|e| format!("Failed to create dir: {e}"))?;

    let out_was_empty = out.is_empty();
    let mut filename = if out_was_empty {
        infer_filename_from_uri(uri)
    } else {
        out.to_string()
    };
    filename = sanitize_filename(&filename);

    let url_inferred = sanitize_filename(&infer_filename_from_uri(uri));
    let url_inferred_part = format!("{url_inferred}{PART_SUFFIX}");
    let filename_was_url_derived = out_was_empty
        || filename == url_inferred
        || filename == url_inferred_part
        || filename.trim_end_matches(PART_SUFFIX) == url_inferred
        || is_placeholder_download_name(&filename)
        || is_placeholder_download_name(filename.trim_end_matches(PART_SUFFIX));

    let part_name = if filename.ends_with(PART_SUFFIX) {
        filename.clone()
    } else {
        format!("{filename}{PART_SUFFIX}")
    };
    let mut part_path = dir_path.join(&part_name);

    let split = options
        .get("split")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(8)
        .max(1) as usize;
    let max_worker_retries = options
        .get("max-worker-retries")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .map(|v| v.max(1).min(u64::from(u32::MAX)) as u32)
        .unwrap_or(CHUNK_MAX_RETRIES);

    let max_conn_per_server = options
        .get("max-connection-per-server")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .map(|v| v.max(1).min(u64::from(u32::MAX)) as usize)
        .unwrap_or(split);
    let mirror_strategy = super::uri_selector::strategy_from_options(options);

    let min_split_size = parse_size_option(options.get("min-split-size"))
        .unwrap_or(DEFAULT_MIN_SPLIT_SIZE)
        .max(1);

    let cookie_jar = load_cookie_jar(options);
    let client = build_client(options, false, false, cookie_jar.clone())?;
    let range_client = if split > 1 {
        build_client(options, false, true, cookie_jar.clone())?
    } else {
        client.clone()
    };
    let base_headers = build_headers(options);
    let headers = headers_for_uri(&base_headers, uri, primary_uri(all_uris, uri), options);
    let stall = StallWatchdog::from_options(options);
    let falloc_mode = {
        let mode = super::falloc::Mode::from_option(options.get("file-allocation"));
        if cfg!(target_os = "android") && mode == super::falloc::Mode::Falloc {
            super::falloc::Mode::None
        } else {
            mode
        }
    };

    let whole_checksum = parse_whole_checksum_option(options)?;
    let piece_checksums = parse_piece_checksums_option(options)?;

    let use_remote_time = options
        .get("remote-time")
        .and_then(json_bool)
        .unwrap_or(false);

    let auto_rename = options
        .get("auto-file-renaming")
        .and_then(json_bool)
        .unwrap_or(true);

    let existing_size = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);

    let mut last_modified_header: Option<String> = None;

    let is_http = is_http_scheme(uri);

    let has_cf_clearance =
        effective_cookies_have_name(cookie_jar.as_ref(), &headers, uri, "cf_clearance");
    let wants_range_probe = split > 1 || filename_was_url_derived;

    let idle_timeout = Some(parse_duration_secs_option(
        options.get("timeout"),
        DEFAULT_IDLE_TIMEOUT_SECS,
    ))
    .filter(|d| !d.is_zero());

    let has_sidecar = existing_size > 0 && chunk_meta_path(&part_path).exists();
    let mut probe_error: Option<String> = None;
    let probe_for_name: Option<ProbeResult> = if is_http && wants_range_probe && !has_cf_clearance {
        let mut attempt: u32 = 0;
        loop {
            if cancel_token.is_cancelled() {
                return Err("Download cancelled".to_string());
            }
            let probed = probe_range_support(&range_client, uri, &headers);
            match probed {
                Ok(p) => break Some(p),
                Err(e)
                    if has_sidecar
                        && !e.contains(CLOUDFLARE_MARKER)
                        && attempt < max_worker_retries
                        && !cancel_token.is_cancelled() =>
                {
                    attempt += 1;
                    eprintln!("Range probe attempt {attempt}/{max_worker_retries} failed: {e}");
                    if !cancellable_sleep(
                        &cancel_token,
                        std::time::Duration::from_secs(u64::from(attempt)),
                    ) {
                        return Err("Download cancelled".to_string());
                    }
                }
                Err(e) => {
                    eprintln!("Range probe failed, falling back to single: {e}");
                    if has_sidecar {
                        probe_error = Some(e);
                    }
                    break None;
                }
            }
        }
    } else {
        if is_http && wants_range_probe && has_cf_clearance {
            eprintln!("Skipping range probe because cf_clearance is present");
        }
        None
    };

    if filename_was_url_derived {
        if let Some(suggested) = probe_for_name
            .as_ref()
            .and_then(|p| p.suggested_filename.as_ref())
        {
            if let Some((new_name, new_part)) =
                adopt_suggested_filename(suggested, &filename, &part_path, dir_path)
            {
                eprintln!("Adopting Content-Disposition filename: {filename:?} -> {new_name:?}");
                *adopted_filename.lock() = Some(new_name.clone());
                filename = new_name;
                part_path = new_part;
            }
        } else if is_http {
            eprintln!(
                "No Content-Disposition filename available, keeping URL-derived name {filename:?}"
            );
        }
    }

    if filename_was_url_derived {
        if let Some(content_type) = probe_for_name
            .as_ref()
            .and_then(|p| p.content_type.as_deref())
        {
            if let Some((new_name, new_part)) =
                adopt_content_type_extension(&filename, content_type, &part_path, dir_path)
            {
                eprintln!("Adding Content-Type extension: {filename:?} -> {new_name:?}");
                *adopted_filename.lock() = Some(new_name.clone());
                filename = new_name;
                part_path = new_part;
            }
        }
    }
    let mut existing_size = existing_size;
    let (part_claim, renamed) = super::part_claim::claim_or_rename(
        dir_path,
        &filename,
        &part_path,
        options,
        auto_rename,
        &cancel_token,
    )?;
    if let Some(renamed) = renamed {
        *adopted_filename.lock() = Some(renamed.filename.clone());
        filename = renamed.filename;
        part_path = renamed.part_path;
        existing_size = 0;
    }

    if let Some(e) = probe_error {
        return Err(if e.contains(CLOUDFLARE_MARKER) {
            e
        } else {
            format!("Range probe failed, partial progress kept: {e}")
        });
    }

    let resume_multi = existing_size > 0 && chunk_meta_path(&part_path).exists();
    let sidecar_probe = if is_http && probe_for_name.is_none() && resume_multi {
        probe_from_sidecar(&part_path)
    } else {
        None
    };
    let mut stale_from_multi: Option<String> = None;
    if is_http && (split > 1 || sidecar_probe.is_some()) {
        match probe_for_name.as_ref().or(sidecar_probe.as_ref()) {
            Some(probe) if multi_chunk_eligible(probe, resume_multi, min_split_size) => {
                if use_remote_time {
                    last_modified_header = probe.last_modified.clone();
                }
                let workers = if resume_multi {
                    split
                } else {
                    (probe.content_length / min_split_size).min(split as u64) as usize
                };
                connections.store(workers as u32, Ordering::Relaxed);
                eprintln!(
                    "run_single_uri_download calling run_multi_chunk: part_path={part_path:?}, filename={filename:?}"
                );
                super::resume_meta::delete(&part_path);
                let mirror_headers = build_mirror_headers(all_uris, &base_headers, options);
                let result = run_multi_chunk(
                    &range_client,
                    all_uris,
                    mirror_strategy,
                    max_conn_per_server,
                    &part_path,
                    probe.content_length,
                    workers,
                    &mirror_headers,
                    std::sync::Arc::clone(&total),
                    std::sync::Arc::clone(&completed),
                    std::sync::Arc::clone(&speed),
                    cancel_token.clone(),
                    &filename,
                    dir_path,
                    throttle.clone(),
                    probe.etag.clone(),
                    probe.last_modified.clone(),
                    url_origin(uri),
                    &chunk_completed,
                    stall.clone(),
                    falloc_mode,
                    max_worker_retries,
                    auto_rename,
                    idle_timeout,
                    probe
                        .final_url
                        .as_ref()
                        .map(|f| (uri.to_string(), f.clone())),
                    (&piece_checksums, &whole_checksum),
                    tracker,
                );
                match result {
                    Err(ref e) if e.contains(STALE_PART_REMOVED) && !is_stale_retry => {
                        stale_from_multi = result.err();
                    }
                    other => {
                        if let Ok(ref path) = other {
                            if let Some(ref lm) = last_modified_header {
                                apply_remote_file_time(path, lm);
                            }
                        }
                        return other;
                    }
                }
            }
            Some(_) => {
                eprintln!("File too small for multi-chunk, using single connection");
            }
            None => {
                if has_cf_clearance {
                    eprintln!(
                        "Range probe skipped (cf_clearance present), using single connection"
                    );
                } else {
                    eprintln!("Server does not support ranges, using single connection");
                }
            }
        }
    }

    if stale_from_multi.is_none() && chunk_meta_path(&part_path).exists() && existing_size > 0 {
        eprintln!("Removing pre-allocated .part before single-connection fallback");
        let _ = fs::remove_file(&part_path);
        delete_chunk_meta(&part_path);
        super::resume_meta::delete(&part_path);
    }
    connections.store(1, Ordering::Relaxed);
    tracker.clear();

    // Reuse the probe's Range shape; some signed-URL CDNs (e.g. Quark) reject a plain GET with 412
    let probe_confirmed_range = is_http
        && split > 1
        && probe_for_name
            .as_ref()
            .map(|p| p.range_supported)
            .unwrap_or(false);
    let single_client = if probe_confirmed_range {
        &range_client
    } else {
        &client
    };

    let mut single_attempt: u32 = 0;
    let result = if let Some(e) = stale_from_multi {
        Err(e)
    } else {
        loop {
            let attempt = run_single_download(
                single_client,
                uri,
                &part_path,
                &headers,
                std::sync::Arc::clone(&total),
                std::sync::Arc::clone(&completed),
                std::sync::Arc::clone(&speed),
                cancel_token.clone(),
                &filename,
                dir_path,
                throttle.clone(),
                stall.clone(),
                filename_was_url_derived,
                probe_confirmed_range,
                auto_rename,
                idle_timeout,
                (&piece_checksums, &whole_checksum),
            );

            match attempt {
                Err(ref e)
                    if single_attempt < max_worker_retries
                        && !cancel_token.is_cancelled()
                        && is_transient_single_error(e, all_uris.len() <= 1) =>
                {
                    single_attempt += 1;
                    let resumed = completed.load(Ordering::Relaxed);
                    eprintln!(
                        "Single-connection attempt {single_attempt}/{max_worker_retries} failed \
                         ({e}); resuming from {resumed} bytes"
                    );
                    speed.store(0, Ordering::Relaxed);
                    if !cancellable_sleep(
                        &cancel_token,
                        std::time::Duration::from_secs(single_attempt as u64),
                    ) {
                        break Err("Download cancelled".to_string());
                    }
                    continue;
                }
                other => break other,
            }
        }
    };

    if let Err(ref e) = result {
        if e.contains(STALE_PART_REMOVED) && !is_stale_retry {
            eprintln!("Retrying download after stale .part removal");
            delete_chunk_meta(&part_path);
            super::resume_meta::delete(&part_path);
            completed.store(0, Ordering::Relaxed);
            total.store(0, Ordering::Relaxed);
            speed.store(0, Ordering::Relaxed);
            for cc in &chunk_completed {
                cc.store(0, Ordering::Relaxed);
            }
            drop(part_claim);
            return run_single_uri_download(
                uri,
                all_uris,
                dir,
                out,
                options,
                total,
                completed,
                speed,
                connections,
                cancel_token,
                throttle,
                chunk_completed,
                adopted_filename,
                true,
                tracker,
            );
        }
    }

    match result {
        Ok((path, lm)) => {
            if use_remote_time {
                if let Some(ref lm_str) = lm {
                    apply_remote_file_time(&path, lm_str);
                }
            }
            Ok(path)
        }
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// 对外 HTTP 下载入口：1:1 移植自上游 `engine/http.rs`
// （`run_http_download_multi` 1206–1240、`run_http_download_tracked` 1242–1326）。
// 差异：
// - 异步 → 阻塞；`SpeedLimiter` → 本地 `super::limits::RateLimiter`；
// - `risuko_util::sync::Mutex` → 本地 `super::mirror::Mutex`；
// - `tracing::info!|warn!` → `eprintln!`。
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_http_download_multi(
    uris: &[String],
    dir: &str,
    out: &str,
    options: &Map<String, Value>,
    total: std::sync::Arc<AtomicU64>,
    completed: std::sync::Arc<AtomicU64>,
    speed: std::sync::Arc<AtomicU64>,
    connections: std::sync::Arc<AtomicU32>,
    cancel_token: super::mirror::CancelToken,
    global_limiter: std::sync::Arc<super::limits::RateLimiter>,
    task_limiter: std::sync::Arc<super::limits::RateLimiter>,
    chunk_completed: Vec<std::sync::Arc<AtomicU64>>,
    adopted_filename: std::sync::Arc<super::mirror::Mutex<Option<String>>>,
) -> Result<PathBuf, String> {
    let tracker = super::mirror::MirrorTracker::default();
    run_http_download_tracked(
        uris,
        dir,
        out,
        options,
        total,
        completed,
        speed,
        connections,
        cancel_token,
        global_limiter,
        task_limiter,
        chunk_completed,
        adopted_filename,
        &tracker,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_http_download_tracked(
    uris: &[String],
    dir: &str,
    out: &str,
    options: &Map<String, Value>,
    total: std::sync::Arc<AtomicU64>,
    completed: std::sync::Arc<AtomicU64>,
    speed: std::sync::Arc<AtomicU64>,
    connections: std::sync::Arc<AtomicU32>,
    cancel_token: super::mirror::CancelToken,
    global_limiter: std::sync::Arc<super::limits::RateLimiter>,
    task_limiter: std::sync::Arc<super::limits::RateLimiter>,
    chunk_completed: Vec<std::sync::Arc<AtomicU64>>,
    adopted_filename: std::sync::Arc<super::mirror::Mutex<Option<String>>>,
    tracker: &super::mirror::MirrorTracker,
) -> Result<PathBuf, String> {
    if uris.is_empty() {
        return Err("no URIs provided".to_string());
    }
    let throttle = super::limits::Throttle::new(global_limiter, task_limiter);
    let strategy = super::uri_selector::strategy_from_options(options);
    let mut stats = super::uri_selector::ServerStats::default();
    let mut tried: Vec<usize> = Vec::new();
    let mut last_err: Option<String> = None;

    loop {
        let idx = match super::uri_selector::pick(strategy, uris, &stats, &tried) {
            Some(i) => i,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    "all mirrors exhausted with no successful download".to_string()
                }))
            }
        };
        tried.push(idx);
        let uri = &uris[idx];
        if uris.len() > 1 {
            eprintln!(
                "Mirror {}/{}: {}",
                tried.len(),
                uris.len(),
                super::uri_selector::host_of(uri)
            );
        }

        let attempt_token = cancel_token.child_token();
        let result = run_single_uri_download(
            uri,
            uris,
            dir,
            out,
            options,
            std::sync::Arc::clone(&total),
            std::sync::Arc::clone(&completed),
            std::sync::Arc::clone(&speed),
            std::sync::Arc::clone(&connections),
            attempt_token,
            throttle.clone(),
            chunk_completed.clone(),
            std::sync::Arc::clone(&adopted_filename),
            false,
            tracker,
        );

        match result {
            Ok(path) => return Ok(path),
            Err(e) => {
                if cancel_token.is_cancelled() {
                    return Err(e);
                }
                stats.record_failure(&super::uri_selector::host_of(uri));
                eprintln!("Mirror {} failed: {e}", super::uri_selector::host_of(uri));
                last_err = Some(e);
                completed.store(0, Ordering::Relaxed);
                total.store(0, Ordering::Relaxed);
                speed.store(0, Ordering::Relaxed);
                for cc in &chunk_completed {
                    cc.store(0, Ordering::Relaxed);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 远端时间戳 + 建议文件名/Content-Type 扩展名采纳：1:1 移植自上游 `engine/http.rs`
// （`apply_remote_file_time`/`parse_http_date`/`set_file_mtime` 4341–4378、
//  `adopt_suggested_filename` 4380–4423、`adopt_content_type_extension` 4425–4449、
//  `filename_with_content_type_extension`/`filename_has_extension`/`content_type_from_headers`/
//  `extension_from_content_type` 4451–4516、`is_placeholder_download_name` 4529–4537、
//  `filename_from_content_disposition` 4539–4578）。
// 差异：`tracing::warn!|info!|debug!` → `eprintln!`。
// ---------------------------------------------------------------------------

pub(crate) fn apply_remote_file_time(path: &Path, last_modified_str: &str) {
    if let Some(time) = parse_http_date(last_modified_str) {
        if let Err(e) = set_file_mtime(path, time) {
            eprintln!("Failed to set remote file time on {}: {e}", path.display());
        } else {
            eprintln!(
                "Set remote file time on {}: {last_modified_str}",
                path.display()
            );
        }
    } else {
        eprintln!("Could not parse Last-Modified header: {last_modified_str}");
    }
}

pub(crate) fn parse_http_date(s: &str) -> Option<std::time::SystemTime> {
    httpdate::parse_http_date(s.trim()).ok()
}

pub(crate) fn set_file_mtime(path: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
    let times = fs::FileTimes::new().set_modified(time);

    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
        fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?
    };

    #[cfg(not(windows))]
    let file = fs::File::open(path).or_else(|_| fs::OpenOptions::new().write(true).open(path))?;

    file.set_times(times)
}

pub(crate) fn adopt_suggested_filename(
    suggested: &str,
    current_filename: &str,
    current_part_path: &Path,
    dir_path: &Path,
) -> Option<(String, std::path::PathBuf)> {
    let candidate = sanitize_filename(suggested);
    eprintln!(
        "adopt_suggested_filename: candidate={candidate:?}, current={current_filename:?}, \
         current_part={current_part_path:?}"
    );
    if candidate.is_empty() || candidate == current_filename {
        eprintln!("adopt_suggested_filename: rejected (empty or same name)");
        return None;
    }
    let current_has_bytes = current_part_path.exists()
        && fs::metadata(current_part_path)
            .map(|m| m.len() > 0)
            .unwrap_or(false);
    eprintln!("adopt_suggested_filename: current_has_bytes={current_has_bytes}");
    if current_has_bytes {
        eprintln!("adopt_suggested_filename: rejected (current .part has bytes)");
        return None;
    }
    let new_part = if candidate.ends_with(PART_SUFFIX) {
        dir_path.join(&candidate)
    } else {
        dir_path.join(format!("{candidate}{PART_SUFFIX}"))
    };
    let new_part_has_bytes = new_part != current_part_path
        && new_part.exists()
        && fs::metadata(&new_part)
            .map(|m| m.len() > 0)
            .unwrap_or(false);
    eprintln!(
        "adopt_suggested_filename: new_part={new_part:?}, new_part_has_bytes={new_part_has_bytes}"
    );
    if new_part_has_bytes {
        eprintln!("adopt_suggested_filename: rejected (target .part has bytes)");
        return None;
    }
    eprintln!("adopt_suggested_filename: accepted -> {candidate:?}, {new_part:?}");
    Some((candidate, new_part))
}

pub(crate) fn adopt_content_type_extension(
    current_filename: &str,
    content_type: &str,
    current_part_path: &Path,
    dir_path: &Path,
) -> Option<(String, std::path::PathBuf)> {
    let candidate = filename_with_content_type_extension(current_filename, Some(content_type))?;
    let new_part = dir_path.join(format!("{candidate}{PART_SUFFIX}"));
    if current_part_path.exists()
        && fs::metadata(current_part_path)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    {
        return Some((candidate, current_part_path.to_path_buf()));
    }
    if new_part != current_part_path
        && new_part.exists()
        && fs::metadata(&new_part)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    {
        return None;
    }
    Some((candidate, new_part))
}

pub(crate) fn filename_with_content_type_extension(
    filename: &str,
    content_type: Option<&str>,
) -> Option<String> {
    if filename_has_extension(filename) {
        return None;
    }
    let ext = extension_from_content_type(content_type?)?;
    let base = filename.strip_suffix(PART_SUFFIX).unwrap_or(filename);
    Some(format!("{base}.{ext}"))
}

pub(crate) fn filename_has_extension(filename: &str) -> bool {
    let base = filename.strip_suffix(PART_SUFFIX).unwrap_or(filename);
    Path::new(base)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| !ext.trim().is_empty())
        .unwrap_or(false)
}

pub(crate) fn content_type_from_headers(headers: &HeaderMap) -> Option<String> {
    use reqwest::header::CONTENT_TYPE;
    let value = headers.get(CONTENT_TYPE)?.to_str().ok()?;
    let mime = value.split(';').next()?.trim().to_ascii_lowercase();
    if mime.is_empty() {
        None
    } else {
        Some(mime)
    }
}

pub(crate) fn extension_from_content_type(content_type: &str) -> Option<&'static str> {
    match content_type {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/bmp" => Some("bmp"),
        "image/svg+xml" => Some("svg"),
        "image/avif" => Some("avif"),
        "video/mp4" => Some("mp4"),
        "video/x-matroska" => Some("mkv"),
        "video/webm" => Some("webm"),
        "video/quicktime" => Some("mov"),
        "video/x-msvideo" => Some("avi"),
        "audio/mpeg" => Some("mp3"),
        "audio/aac" => Some("aac"),
        "audio/ogg" => Some("ogg"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "audio/flac" => Some("flac"),
        "application/pdf" => Some("pdf"),
        "application/zip" => Some("zip"),
        "application/gzip" => Some("gz"),
        "application/x-7z-compressed" => Some("7z"),
        "application/vnd.rar" => Some("rar"),
        "application/json" => Some("json"),
        "application/xml" | "text/xml" => Some("xml"),
        "application/x-bittorrent" => Some("torrent"),
        "text/plain" => Some("txt"),
        "text/html" => Some("html"),
        "text/css" => Some("css"),
        "text/csv" => Some("csv"),
        "text/vtt" => Some("vtt"),
        _ => None,
    }
}

pub(crate) fn is_placeholder_download_name(name: &str) -> bool {
    if name == "download" {
        return true;
    }
    let Some(rest) = name.strip_prefix("download-") else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit())
}

pub(crate) fn filename_from_content_disposition(headers: &HeaderMap) -> Option<String> {
    let raw_bytes = headers.get("content-disposition")?.as_bytes();
    let raw = String::from_utf8_lossy(raw_bytes);

    let mut star_value: Option<String> = None;
    let mut plain_value: Option<String> = None;

    for part in raw.split(';') {
        let part = part.trim();
        if let Some(rest) = part
            .strip_prefix("filename*=")
            .or_else(|| part.strip_prefix("FILENAME*="))
        {
            if let Some(encoded) = rest
                .split_once('\'')
                .and_then(|(_charset, remainder)| remainder.split_once('\''))
                .map(|(_lang, encoded)| encoded)
            {
                star_value = Some(url_decode(encoded.trim_matches('"')));
            }
        } else if let Some(rest) = part
            .strip_prefix("filename=")
            .or_else(|| part.strip_prefix("FILENAME="))
            .or_else(|| part.strip_prefix("Filename="))
        {
            let val = rest.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                plain_value = Some(url_decode(val));
            }
        }
    }

    let candidate = star_value.or(plain_value)?;
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(sanitize_filename(trimmed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = format!(
                "qw-risuko-http-{}-{:?}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn probe(content_length: u64, range_supported: bool) -> ProbeResult {
        ProbeResult {
            content_length,
            etag: Some("\"abc\"".to_string()),
            last_modified: None,
            suggested_filename: None,
            content_type: None,
            range_supported,
            final_url: None,
        }
    }

    #[test]
    fn piece_size_stays_on_piece_grid_and_clamps() {
        assert_eq!(choose_piece_size(PIECE_SIZE, 4), PIECE_SIZE);
        // 上游公式是 content_length / (workers * 4)，64MiB / 32 = 2MiB
        assert_eq!(choose_piece_size(64 * 1024 * 1024, 8), 2 * PIECE_SIZE);
        assert_eq!(choose_piece_size(u64::MAX / 2, 64), MAX_PIECE_SIZE);
        assert_eq!(choose_piece_size(3 * PIECE_SIZE, 1), PIECE_SIZE);
    }

    #[test]
    fn multi_chunk_needs_range_and_enough_pieces() {
        let big = 8 * DEFAULT_MIN_SPLIT_SIZE;
        assert!(multi_chunk_eligible(
            &probe(big, true),
            false,
            DEFAULT_MIN_SPLIT_SIZE
        ));
        assert!(!multi_chunk_eligible(
            &probe(big, false),
            false,
            DEFAULT_MIN_SPLIT_SIZE
        ));
        assert!(!multi_chunk_eligible(
            &probe(DEFAULT_MIN_SPLIT_SIZE / 2, true),
            false,
            DEFAULT_MIN_SPLIT_SIZE
        ));
        assert!(multi_chunk_eligible(
            &probe(DEFAULT_MIN_SPLIT_SIZE / 2, true),
            true,
            DEFAULT_MIN_SPLIT_SIZE
        ));
    }

    #[test]
    fn etag_comparison_requires_strong_tags() {
        assert!(etags_strongly_equal("\"a\"", "\"a\""));
        assert!(!etags_strongly_equal("W/\"a\"", "W/\"a\""));
        assert!(!etags_strongly_equal("\"a\"", "W/\"a\""));
        assert!(is_strong_etag("\"a\""));
        assert!(!has_resume_validator(&None, &None));
        assert!(has_resume_validator(&None, &Some("date".into())));
    }

    #[test]
    fn part_names_get_suffix_and_sanitizing() {
        let dir = Path::new("/tmp/x");
        assert_eq!(
            part_file_path(dir, "a.bin").file_name().unwrap(),
            "a.bin.part"
        );
        let with_control = part_file_path(dir, "dir/a\u{7}b.bin");
        assert_eq!(with_control.file_name().unwrap(), "a_b.bin.part");
        let plain = part_file_path(dir, "dir/a:b.bin");
        assert!(plain.to_string_lossy().ends_with(".part"));
    }

    #[test]
    fn chunk_meta_round_trips_and_is_dropped_on_size_mismatch() {
        let tmp = TempDir::new();
        let part = tmp.path().join("f.bin.part");
        fs::write(&part, vec![0u8; 32]).unwrap();
        let meta = ChunkMeta {
            version: META_VERSION,
            content_length: 32,
            piece_size: PIECE_SIZE as u32,
            etag: Some("\"abc\"".to_string()),
            last_modified: None,
            origin: None,
            pieces: vec![PieceProgress { i: 0, c: 32 }],
        };
        write_piece_meta(&part, &meta);
        let loaded = load_piece_meta(&part, 32, &Some("\"abc\"".to_string()), &None, &None)
            .expect("meta should load");
        assert_eq!(loaded.pieces.len(), 1);
        assert_eq!(loaded.pieces[0].c, 32);

        assert!(load_piece_meta(&part, 64, &Some("\"abc\"".to_string()), &None, &None).is_none());
        assert!(!chunk_meta_path(&part).exists());
    }

    #[test]
    fn chunk_meta_pieces_are_clamped_to_disk_length() {
        let tmp = TempDir::new();
        let part = tmp.path().join("g.bin.part");
        fs::write(&part, vec![0u8; 8]).unwrap();
        let meta = ChunkMeta {
            version: META_VERSION,
            content_length: 16,
            piece_size: PIECE_SIZE as u32,
            etag: Some("\"abc\"".to_string()),
            last_modified: None,
            origin: None,
            pieces: vec![PieceProgress { i: 0, c: 12 }, PieceProgress { i: 1, c: 4 }],
        };
        write_piece_meta(&part, &meta);
        let loaded =
            load_piece_meta(&part, 16, &Some("\"abc\"".to_string()), &None, &None).unwrap();
        assert_eq!(loaded.pieces.len(), 1);
        assert_eq!(loaded.pieces[0].c, 8);
    }

    #[test]
    fn relocate_moves_part_and_meta() {
        let tmp = TempDir::new();
        let old_dir = tmp.path().join("old");
        let new_dir = tmp.path().join("new");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let part = part_file_path(&old_dir, "movie.bin");
        fs::write(&part, b"hello").unwrap();
        let meta = ChunkMeta {
            version: META_VERSION,
            content_length: 5,
            piece_size: PIECE_SIZE as u32,
            etag: Some("\"abc\"".to_string()),
            last_modified: None,
            origin: None,
            pieces: vec![PieceProgress { i: 0, c: 5 }],
        };
        write_piece_meta(&part, &meta);

        assert!(relocate_partial(
            old_dir.to_str().unwrap(),
            "movie.bin",
            new_dir.to_str().unwrap(),
            "renamed.bin"
        )
        .unwrap());

        assert!(!part.exists());
        let moved = part_file_path(&new_dir, "renamed.bin");
        assert_eq!(fs::read(&moved).unwrap(), b"hello");
        assert!(chunk_meta_path(&moved).exists());
    }

    #[test]
    fn truncate_oversized_part_shrinks_file() {
        let tmp = TempDir::new();
        let path = tmp.path().join("big.part");
        fs::write(&path, vec![0u8; 16]).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        truncate_oversized_part(&file, 8).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 8);
        truncate_oversized_part(&file, 16).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 8);
    }

    #[test]
    fn piece_queue_claims_in_order_and_tracks_state() {
        let q = PieceQueue::new(3 * PIECE_SIZE + 7);
        assert_eq!(q.pieces.len(), 4);
        assert_eq!(q.pieces[3].length as u64, 7);
        assert!(q.has_free() && !q.has_inflight() && !q.is_finished());

        let a = q.claim_next().unwrap();
        let b = q.claim_next().unwrap();
        assert_eq!((a, b), (0, 1));
        assert_eq!(q.free_count.load(Ordering::Acquire), 2);
        q.complete(a);
        assert!(q.is_finished() == false);
        assert_eq!(q.done_count.load(Ordering::Acquire), 1);
        // 释放后指针回收到更小下标，下次从该处继续
        q.release(b);
        assert_eq!(q.claim_next().unwrap(), 1);
    }

    #[test]
    fn piece_queue_exhausts_and_reports_finished() {
        let q = PieceQueue::with_piece_size(2 * PIECE_SIZE, PIECE_SIZE);
        for _ in 0..2 {
            let i = q.claim_next().unwrap();
            q.complete(i);
        }
        assert!(q.claim_next().is_none());
        assert!(q.is_finished());
    }

    #[test]
    fn wait_for_change_returns_immediately_without_inflight() {
        let q = PieceQueue::new(PIECE_SIZE);
        assert!(!q.wait_for_change_timeout(Some(std::time::Duration::from_millis(5))));
    }

    #[test]
    fn wait_for_change_wakes_on_release() {
        let q = std::sync::Arc::new(PieceQueue::with_piece_size(PIECE_SIZE, PIECE_SIZE));
        let i = q.claim_next().unwrap();
        let waiter = std::sync::Arc::clone(&q);
        let t = std::thread::spawn(move || waiter.wait_for_change());
        std::thread::sleep(std::time::Duration::from_millis(20));
        q.release(i);
        t.join().unwrap();
        assert!(q.has_free());
    }

    #[test]
    fn stall_watchdog_parses_options() {
        let mut m = Map::new();
        assert!(!StallWatchdog::from_options(&m).is_enabled());
        m.insert("lowest-speed-limit".into(), Value::from(1024));
        let w = StallWatchdog::from_options(&m);
        assert_eq!(w.lowest_speed, 1024);
        assert_eq!(w.timeout, std::time::Duration::from_secs(30));
        assert!(w.is_enabled() && !w.tripped());
        m.insert("lowest-speed-limit-timeout".into(), Value::from(5u64));
        assert_eq!(
            StallWatchdog::from_options(&m).timeout,
            std::time::Duration::from_secs(5)
        );
        assert!(!StallWatchdog::disabled().is_enabled());
    }

    #[test]
    fn snapshot_piece_meta_only_records_started_pieces_with_validator() {
        let q = PieceQueue::with_piece_size(3 * PIECE_SIZE, PIECE_SIZE);
        q.pieces[0]
            .completed
            .store(PIECE_SIZE as u32, Ordering::Relaxed);
        q.pieces[1].completed.store(123, Ordering::Relaxed);
        q.complete(0);

        let etag = Some("\"abc\"".to_string());
        let meta = snapshot_piece_meta(&q, 3 * PIECE_SIZE, &etag, &None, &None);
        assert_eq!(meta.version, META_VERSION);
        assert_eq!(meta.piece_size as u64, PIECE_SIZE);
        assert_eq!(meta.pieces.len(), 2);
        assert_eq!((meta.pieces[0].i, meta.pieces[0].c), (0, PIECE_SIZE as u32));
        assert_eq!((meta.pieces[1].i, meta.pieces[1].c), (1, 123));

        // 没有强校验器时不落分片表
        let weak = snapshot_piece_meta(&q, 3 * PIECE_SIZE, &None, &None, &None);
        assert!(weak.pieces.is_empty());
    }

    #[test]
    fn probe_from_sidecar_roundtrips_and_rejects_stale_meta() {
        let dir = std::env::temp_dir().join(format!(
            "qwget-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let part = dir.join("file.bin");
        fs::write(&part, vec![0u8; 100]).unwrap();
        let q = PieceQueue::with_piece_size(100, PIECE_SIZE);
        q.pieces[0].completed.store(40, Ordering::Relaxed);
        let etag = Some("\"v1\"".to_string());
        let meta = snapshot_piece_meta(&q, 100, &etag, &None, &None);
        write_piece_meta(&part, &meta);

        let probed = probe_from_sidecar(&part).expect("有效侧车应可探测");
        assert_eq!(probed.content_length, 100);
        assert_eq!(probed.etag.as_deref(), Some("\"v1\""));
        assert!(probed.range_supported);

        // 文件比记录的 content_length 长 → 视为过期
        fs::write(&part, vec![0u8; 120]).unwrap();
        assert!(probe_from_sidecar(&part).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloudflare_block_detection_covers_markers() {
        let mut h = HeaderMap::new();
        assert!(!looks_like_cloudflare_block(&h, 200));
        h.insert("cf-ray", "abc".parse().unwrap());
        assert!(!looks_like_cloudflare_block(&h, 200));
        assert!(looks_like_cloudflare_block(&h, 403));

        let mut h2 = HeaderMap::new();
        h2.insert("server", "cloudflare".parse().unwrap());
        assert!(looks_like_cloudflare_block(&h2, 503));

        let mut h3 = HeaderMap::new();
        h3.insert("cf-mitigated", "challenge".parse().unwrap());
        assert!(looks_like_cloudflare_block(&h3, 429));

        let mut h4 = HeaderMap::new();
        h4.insert("server", "nginx".parse().unwrap());
        assert!(!looks_like_cloudflare_block(&h4, 403));
        assert_eq!(CLOUDFLARE_MARKER, "[cloudflare-challenge]");
    }

    #[test]
    fn cookie_name_matching_is_case_insensitive_and_scoped() {
        let mut h = HeaderMap::new();
        h.insert(COOKIE, "cf_clearance=1; SID=2".parse().unwrap());
        assert!(headers_have_cookie_name(&h, "cf_clearance"));
        assert!(headers_have_cookie_name(&h, "sid"));
        assert!(!headers_have_cookie_name(&h, "clear"));
        assert!(!cookie_header_has_name("a=1; b=2", "c"));
        assert!(cookie_header_has_name("a=1; b=2", "B"));
    }

    #[test]
    fn cloudflare_error_carries_marker_and_host() {
        let msg = cloudflare_error("https://cdn.example.com/a/b?x=1", 403);
        assert!(msg.starts_with(CLOUDFLARE_MARKER));
        assert!(msg.contains("host=cdn.example.com"));
        assert!(msg.contains("status=403"));
        assert!(cloudflare_error("not a url", 503).contains("host=unknown"));
    }

    #[test]
    fn loggable_headers_strip_credentials() {
        let mut map = HeaderMap::new();
        map.insert("set-cookie", "sid=secret-1".parse().unwrap());
        map.insert("Authorization", "Bearer secret-2".parse().unwrap());
        map.insert("cookie", "jar=secret-3".parse().unwrap());
        map.insert("proxy-authorization", "Basic secret-4".parse().unwrap());
        map.insert("content-type", "text/html".parse().unwrap());
        let text = loggable_headers(&map);
        assert!(text.contains("content-type"));
        for secret in ["secret-1", "secret-2", "secret-3", "secret-4"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    #[test]
    fn retry_budget_resets_on_progress_and_backoff_caps() {
        let mut r = 0u32;
        assert!(charge_retry_if_no_progress(&mut r, 0));
        assert!(charge_retry_if_no_progress(&mut r, 0));
        assert_eq!(r, 2);
        assert!(!charge_retry_if_no_progress(&mut r, 17));
        assert_eq!(r, 0);
        assert_eq!(
            partial_error_backoff(1),
            std::time::Duration::from_millis(50)
        );
        assert_eq!(
            partial_error_backoff(99),
            std::time::Duration::from_millis(250)
        );
        assert_eq!(
            partial_error_backoff(0),
            std::time::Duration::from_millis(50)
        );
    }

    #[test]
    fn http_error_status_parses_only_prefixed_errors() {
        assert_eq!(http_error_status("HTTP error: 404"), Some(404));
        assert_eq!(http_error_status("HTTP error:  410 "), Some(410));
        assert_eq!(http_error_status("timeout"), None);
        assert_eq!(http_error_status("HTTP error: abc"), None);
    }

    #[test]
    fn part_path_and_filename_inference() {
        assert_eq!(
            infer_filename_from_uri("https://x/a%20b.zip?q=1#f"),
            "a b.zip"
        );
        assert_eq!(infer_filename_from_uri("https://x/"), "download");
        assert_eq!(infer_filename_from_uri("https://x/noext"), "download");
        let p = initial_part_path("/tmp", "", "https://x/movie.mkv");
        assert_eq!(p.file_name().unwrap(), "movie.mkv.part");
        let q = initial_part_path("/tmp", "given.bin.part", "https://x/a");
        assert_eq!(q.file_name().unwrap(), "given.bin.part");
    }

    #[test]
    fn cancellable_sleep_honours_cancel_flag() {
        use super::super::mirror::CancelToken;
        let token = CancelToken::new();
        assert!(cancellable_sleep(
            &token,
            std::time::Duration::from_millis(10)
        ));
        let token = CancelToken::new();
        token.cancel();
        assert!(!cancellable_sleep(
            &token,
            std::time::Duration::from_secs(5)
        ));
    }

    #[test]
    fn piece_download_error_variants_are_distinct() {
        assert_ne!(
            PieceDownloadError::Cancelled,
            PieceDownloadError::Source("x".into())
        );
        assert_eq!(
            PieceDownloadError::Changed("etag".into()),
            PieceDownloadError::Changed("etag".into())
        );
    }

    #[test]
    fn parse_content_range_handles_star_and_bounds() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            Some(ContentRange {
                start: 0,
                end: 99,
                total: Some(1000)
            })
        );
        assert_eq!(
            parse_content_range("BYTES 5-9/*"),
            Some(ContentRange {
                start: 5,
                end: 9,
                total: None
            })
        );
        assert_eq!(parse_content_range("bytes 9-5/100"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
        assert_eq!(parse_content_range("garbage"), None);
    }

    #[test]
    fn download_piece_stream_writes_range_at_offset() {
        use super::super::limits::{RateLimiter, Throttle};
        use std::sync::Arc;

        // 20 字节假文件，第 5..=14 字节是 'a'..'j'
        let dir = std::env::temp_dir().join(format!(
            "qwget-piece-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file.bin");
        fs::write(&path, vec![b'.'; 20]).unwrap();
        let file = Arc::new(fs::OpenOptions::new().write(true).open(&path).unwrap());

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let handle = std::thread::spawn(move || {
            let req = server.recv().unwrap();
            let range = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Range"))
                .map(|h| h.value.as_str().to_string())
                .unwrap_or_default();
            let (start, end) = range
                .trim_start_matches("bytes=")
                .split_once('-')
                .map(|(a, b)| (a.parse::<u64>().unwrap(), b.parse::<u64>().unwrap()))
                .unwrap();
            let body: Vec<u8> = (start..=end).map(|i| b'a' + (i - start) as u8).collect();
            let mut resp = tiny_http::Response::from_data(body).with_status_code(206);
            resp = resp.with_header(
                tiny_http::Header::from_bytes(
                    &b"Content-Range"[..],
                    format!("bytes {start}-{end}/20").as_bytes(),
                )
                .unwrap(),
            );
            resp = resp.with_header(
                tiny_http::Header::from_bytes(&b"Content-Encoding"[..], &b"identity"[..]).unwrap(),
            );
            req.respond(resp).unwrap();
        });

        let client = reqwest::blocking::Client::new();
        let completed = Arc::new(AtomicU64::new(0));
        let piece_completed = Arc::new(AtomicU32::new(0));
        let token = super::super::mirror::CancelToken::new();
        let throttle = Throttle::new(
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RateLimiter::unlimited()),
        );
        let mut final_url = None;
        let mut headers = HeaderMap::new();
        headers.insert("x-test", "1".parse().unwrap());

        download_piece_stream(
            &client,
            &format!("http://127.0.0.1:{port}/file"),
            &headers,
            ChunkRange::new(5, 14),
            &file,
            &completed,
            &token,
            &throttle,
            None,
            None,
            None,
            &piece_completed,
            Some(20),
            None,
            &mut final_url,
        )
        .expect("分片下载应成功");
        handle.join().unwrap();

        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..5], b".....");
        assert_eq!(&bytes[5..=14], b"abcdefghij");
        assert_eq!(&bytes[15..], b".....");
        assert_eq!(completed.load(Ordering::Relaxed), 10);
        assert_eq!(piece_completed.load(Ordering::Relaxed), 10);
        assert!(final_url.unwrap().contains("/file"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn piece_workers_download_multi_piece_file_end_to_end() {
        use super::super::limits::Throttle;
        use super::super::mirror::{CancelToken, MirrorPool};
        use super::super::uri_selector::Strategy;
        use std::sync::Arc;

        const TOTAL: usize = 100;
        const PIECE: u64 = 30;
        let payload: Vec<u8> = (0..TOTAL).map(|i| (i as u8).wrapping_mul(7)).collect();

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let served = Arc::new(AtomicU64::new(0));
        let served_srv = Arc::clone(&served);
        let payload_srv = payload.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..4 {
                let req = match server.recv() {
                    Ok(r) => r,
                    Err(_) => break,
                };
                let range = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Range"))
                    .map(|h| h.value.as_str().to_string())
                    .unwrap_or_default();
                let (start, end) = range
                    .trim_start_matches("bytes=")
                    .split_once('-')
                    .map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()))
                    .unwrap();
                served_srv.fetch_add(1, Ordering::Relaxed);
                let body = payload_srv[start..=end].to_vec();
                let mut resp = tiny_http::Response::from_data(body).with_status_code(206);
                resp = resp.with_header(
                    tiny_http::Header::from_bytes(
                        &b"Content-Range"[..],
                        format!("bytes {start}-{end}/{TOTAL}").as_bytes(),
                    )
                    .unwrap(),
                );
                resp = resp.with_header(
                    tiny_http::Header::from_bytes(&b"Content-Encoding"[..], &b"identity"[..])
                        .unwrap(),
                );
                let _ = req.respond(resp);
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "qwget-workers-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("multi.bin");
        let f = fs::File::create(&path).unwrap();
        f.set_len(TOTAL as u64).unwrap();
        drop(f);
        let file = Arc::new(fs::OpenOptions::new().write(true).open(&path).unwrap());

        let uri = format!("http://127.0.0.1:{port}/multi.bin");
        let pool = Arc::new(MirrorPool::new(vec![uri], Strategy::Inorder, 4, None));
        let queue = Arc::new(PieceQueue::with_piece_size(TOTAL as u64, PIECE));
        let completed = Arc::new(AtomicU64::new(0));
        let cancel = CancelToken::new();
        let client = reqwest::blocking::Client::new();
        let headers = vec![HeaderMap::new()];
        let throttles = Throttle::unlimited();

        let mut handles = Vec::new();
        for worker_id in 0..2 {
            let client = client.clone();
            let pool = Arc::clone(&pool);
            let file = Arc::clone(&file);
            let queue = Arc::clone(&queue);
            let completed = Arc::clone(&completed);
            let cancel = cancel.clone();
            let headers = headers.clone();
            let throttle =
                Throttle::new(Arc::clone(throttles.global()), Arc::clone(throttles.task()));
            handles.push(std::thread::spawn(move || {
                piece_worker(
                    worker_id,
                    &client,
                    pool,
                    &headers,
                    file,
                    queue,
                    completed,
                    cancel,
                    throttle,
                    None,
                    None,
                    Some(TOTAL as u64),
                    None,
                    3,
                    None,
                )
            }));
        }
        for h in handles {
            h.join().unwrap().expect("worker 应正常结束");
        }
        let _ = handle.join();

        assert_eq!(fs::read(&path).unwrap(), payload);
        assert_eq!(completed.load(Ordering::Relaxed), TOTAL as u64);
        assert!(queue.is_finished());
        assert!(!pool.is_changed());
        assert_eq!(served.load(Ordering::Relaxed), 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_multi_chunk_downloads_and_finalizes() {
        use super::super::falloc::Mode;
        use super::super::limits::Throttle;
        use super::super::mirror::{CancelToken, MirrorTracker};
        use super::super::uri_selector::Strategy;
        use std::sync::Arc;

        const PIECE: usize = 1024 * 1024;
        const PIECES: usize = 3;
        const TOTAL: usize = PIECE * PIECES;
        let payload: Vec<u8> = (0..TOTAL).map(|i| (i % 251) as u8).collect();

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let payload_srv = Arc::new(payload.clone());
        let handle = std::thread::spawn(move || {
            for _ in 0..PIECES {
                let req = match server.recv() {
                    Ok(r) => r,
                    Err(_) => break,
                };
                let range = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Range"))
                    .map(|h| h.value.as_str().to_string())
                    .unwrap_or_default();
                let (start, end) = range
                    .trim_start_matches("bytes=")
                    .split_once('-')
                    .map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()))
                    .unwrap();
                let body = payload_srv[start..=end].to_vec();
                let mut resp = tiny_http::Response::from_data(body).with_status_code(206);
                resp = resp.with_header(
                    tiny_http::Header::from_bytes(
                        &b"Content-Range"[..],
                        format!("bytes {start}-{end}/{TOTAL}").as_bytes(),
                    )
                    .unwrap(),
                );
                resp = resp.with_header(
                    tiny_http::Header::from_bytes(&b"Content-Encoding"[..], &b"identity"[..])
                        .unwrap(),
                );
                let _ = req.respond(resp);
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "qwget-multichunk-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let part = dir.join("big.bin.part");
        let uri = format!("http://127.0.0.1:{port}/big.bin");
        let total = Arc::new(AtomicU64::new(0));
        let completed = Arc::new(AtomicU64::new(0));
        let speed = Arc::new(AtomicU64::new(0));
        let cancel = CancelToken::new();
        let chunk_completed: Vec<Arc<AtomicU64>> =
            (0..2).map(|_| Arc::new(AtomicU64::new(0))).collect();
        let tracker = MirrorTracker::default();
        let client = reqwest::blocking::Client::new();

        let out = run_multi_chunk(
            &client,
            std::slice::from_ref(&uri),
            Strategy::Inorder,
            4,
            &part,
            TOTAL as u64,
            2,
            &[HeaderMap::new()],
            Arc::clone(&total),
            Arc::clone(&completed),
            Arc::clone(&speed),
            cancel.clone(),
            "big.bin",
            &dir,
            Throttle::unlimited(),
            None,
            None,
            None,
            &chunk_completed,
            StallWatchdog::disabled(),
            Mode::Trunc,
            3,
            false,
            None,
            None,
            (&None, &None),
            &tracker,
        )
        .expect("多分片下载应成功");
        let _ = handle.join();

        assert_eq!(out, dir.join("big.bin"));
        assert_eq!(fs::read(&out).unwrap(), payload);
        assert_eq!(completed.load(Ordering::Relaxed), TOTAL as u64);
        assert_eq!(total.load(Ordering::Relaxed), TOTAL as u64);
        assert_eq!(speed.load(Ordering::Relaxed), 0);
        assert!(!part.exists());
        assert!(!chunk_meta_path(&part).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_output_checks_whole_and_piece_checksums() {
        use super::super::hasher::{PieceChecksums, WholeChecksum};
        let dir = std::env::temp_dir().join(format!(
            "qwget-verify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.bin");
        fs::write(&path, b"hello world").unwrap();

        // sha256("hello world")
        let good = WholeChecksum::parse(
            "sha-256:b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9",
        )
        .unwrap();
        verify_output(&path, 11, &None, &Some(good.clone())).expect("整文件校验应通过");
        assert!(path.exists());

        let bad = WholeChecksum::parse(
            "sha-256:0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        let err = verify_output(&path, 11, &None, &Some(bad)).unwrap_err();
        assert!(err.contains("checksum mismatch"));
        assert!(!path.exists(), "校验失败应删除输出文件");

        fs::write(&path, b"hello world").unwrap();
        let pieces = PieceChecksums::parse(
            "sha-256:b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9",
        )
        .unwrap();
        verify_pieces_and_whole(&path, 11, &pieces, &good).expect("分片+整文件校验应通过");

        let too_many = PieceChecksums::parse(&format!(
            "sha-256:{},{}",
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9",
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        ))
        .unwrap();
        let err = verify_output(&path, 11, &Some(too_many), &None).unwrap_err();
        assert!(err.contains("count mismatch"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn test_headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                reqwest::header::HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn test_tmp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qwget-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn filename_from_rfc5987_utf8_multibyte() {
        let headers = test_headers(&[(
            "content-disposition",
            "attachment; filename*=UTF-8''%E4%B8%AD.txt",
        )]);
        assert_eq!(
            filename_from_content_disposition(&headers).as_deref(),
            Some("\u{4e2d}.txt")
        );
    }

    #[test]
    fn filename_strips_path_traversal() {
        let headers = test_headers(&[(
            "content-disposition",
            "attachment; filename=\"../../etc/passwd\"",
        )]);
        let got = filename_from_content_disposition(&headers).unwrap();
        assert!(!got.contains('/'));
        assert!(!got.contains('\\'));
    }

    #[test]
    fn filename_absent_returns_none() {
        let headers = test_headers(&[("content-type", "application/zip")]);
        assert_eq!(filename_from_content_disposition(&headers), None);
    }

    #[test]
    fn content_type_adds_extension_to_extensionless_filename() {
        assert_eq!(
            filename_with_content_type_extension("download", Some("image/png")).as_deref(),
            Some("download.png")
        );
        assert_eq!(
            filename_with_content_type_extension("download.part", Some("image/png")).as_deref(),
            Some("download.png")
        );
    }

    #[test]
    fn content_type_does_not_replace_existing_extension() {
        assert_eq!(
            filename_with_content_type_extension("photo.jpg", Some("image/png")),
            None
        );
    }

    #[test]
    fn content_type_ignores_unknown_mime() {
        assert_eq!(
            filename_with_content_type_extension("download", Some("application/octet-stream")),
            None
        );
    }

    #[test]
    fn adopt_suggested_filename_proceeds_when_finalized_target_exists() {
        let dir = test_tmp_dir("adopt-exists");
        let current_part = dir.join("download.part");
        fs::write(&current_part, b"").unwrap();
        fs::write(dir.join("Report.pdf"), b"existing").unwrap();
        let (name, new_part) =
            adopt_suggested_filename("Report.pdf", "download", &current_part, &dir).unwrap();
        assert_eq!(name, "Report.pdf");
        assert_eq!(new_part, dir.join("Report.pdf.part"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn adopt_suggested_filename_skips_when_other_part_in_progress() {
        let dir = test_tmp_dir("adopt-inflight");
        let current_part = dir.join("download.part");
        fs::write(&current_part, b"").unwrap();
        fs::write(dir.join("Report.pdf.part"), b"halfway").unwrap();
        let result = adopt_suggested_filename("Report.pdf", "download", &current_part, &dir);
        assert!(
            result.is_none(),
            "must not adopt when another .part is mid-flight"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn adopt_suggested_filename_proceeds_when_target_clear() {
        let dir = test_tmp_dir("adopt-clear");
        let current_part = dir.join("download.part");
        fs::write(&current_part, b"").unwrap();
        let (name, new_part) =
            adopt_suggested_filename("Report.pdf", "download", &current_part, &dir).unwrap();
        assert_eq!(name, "Report.pdf");
        assert_eq!(new_part, dir.join("Report.pdf.part"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_remote_file_time_sets_last_modified() {
        let dir = test_tmp_dir("mtime");
        let path = dir.join("download.bin");
        fs::write(&path, b"content").unwrap();
        let last_modified = "Sun, 06 Nov 1994 08:49:37 GMT";
        let expected = parse_http_date(last_modified).unwrap();
        apply_remote_file_time(&path, last_modified);
        let actual = fs::metadata(&path).unwrap().modified().unwrap();
        let difference = actual
            .duration_since(expected)
            .unwrap_or_else(|error| error.duration());
        assert!(
            difference <= std::time::Duration::from_secs(2),
            "expected mtime {expected:?}, got {actual:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_remote_file_time_ignores_set_time_errors() {
        let dir = test_tmp_dir("mtime-missing");
        let missing_path = dir.join("missing.bin");
        apply_remote_file_time(&missing_path, "Sun, 06 Nov 1994 08:49:37 GMT");
        assert!(!missing_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_range_support_detects_partial_content_and_metadata() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let uri = format!("http://{addr}/file.bin");
        let uri_for_thread = uri.clone();
        let handle = std::thread::spawn(move || {
            for i in 0..3 {
                let req = server.recv().unwrap();
                assert_eq!(req.url(), "/file.bin");
                let range = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Range"))
                    .map(|h| h.value.as_str().to_string());
                assert_eq!(range.as_deref(), Some("bytes=0-0"));
                let resp = match i {
                    0 => tiny_http::Response::from_string("a")
                        .with_status_code(206)
                        .with_header(
                            "Content-Range: bytes 0-0/1234"
                                .parse::<tiny_http::Header>()
                                .unwrap(),
                        )
                        .with_header("ETag: \"abc\"".parse::<tiny_http::Header>().unwrap())
                        .with_header(
                            "Last-Modified: Sun, 06 Nov 1994 08:49:37 GMT"
                                .parse::<tiny_http::Header>()
                                .unwrap(),
                        )
                        .with_header(
                            "Content-Disposition: attachment; filename=\"report.pdf\""
                                .parse::<tiny_http::Header>()
                                .unwrap(),
                        )
                        .with_header(
                            "Content-Type: application/pdf"
                                .parse::<tiny_http::Header>()
                                .unwrap(),
                        ),
                    1 => tiny_http::Response::from_string("x")
                        .with_status_code(200)
                        .with_header(
                            "Content-Encoding: gzip"
                                .parse::<tiny_http::Header>()
                                .unwrap(),
                        ),
                    _ => tiny_http::Response::from_string("no").with_status_code(403),
                };
                req.respond(resp).unwrap();
            }
        });
        let client = build_client(&Map::new(), false, false, None).unwrap();
        let headers = HeaderMap::new();

        let probe = probe_range_support(&client, &uri_for_thread, &headers).unwrap();
        assert!(probe.range_supported);
        assert_eq!(probe.content_length, 1234);
        assert_eq!(probe.etag.as_deref(), Some("\"abc\""));
        assert_eq!(
            probe.last_modified.as_deref(),
            Some("Sun, 06 Nov 1994 08:49:37 GMT")
        );
        assert_eq!(probe.suggested_filename.as_deref(), Some("report.pdf"));
        assert_eq!(probe.content_type.as_deref(), Some("application/pdf"));
        assert_eq!(probe.final_url.as_deref(), Some(uri_for_thread.as_str()));

        let probe2 = probe_range_support(&client, &uri_for_thread, &headers).unwrap();
        assert!(!probe2.range_supported);
        assert_eq!(probe2.content_length, 0);

        let err = probe_range_support(&client, &uri_for_thread, &headers).unwrap_err();
        assert!(err.contains("403"), "{err}");
        handle.join().unwrap();
    }

    #[test]
    fn build_client_applies_options_and_loads_netscape_cookies() {
        let dir = test_tmp_dir("client-opts");
        let cookies = dir.join("cookies.txt");
        fs::write(
            &cookies,
            "# Netscape HTTP Cookie File\n.example.com\tTRUE\t/\tFALSE\t0\tsid\tabc\n",
        )
        .unwrap();
        let mut options = Map::new();
        options.insert(
            "load-cookies".into(),
            Value::String(cookies.display().to_string()),
        );
        options.insert("user-agent".into(), Value::String("qwget-test/1.0".into()));
        let jar = load_cookie_jar(&options).expect("cookies.txt 应加载成功");
        let client = build_client(&options, true, true, Some(jar)).unwrap();

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let handle = std::thread::spawn(move || {
            let req = server.recv().unwrap();
            let ua = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("User-Agent"))
                .map(|h| h.value.as_str().to_string());
            let _ = req.respond(tiny_http::Response::from_string("ok"));
            ua
        });
        let resp = client
            .get(format!("http://{addr}/"))
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(resp, "ok");
        assert_eq!(handle.join().unwrap().as_deref(), Some("qwget-test/1.0"));

        let mut bad = Map::new();
        bad.insert("all-proxy".into(), Value::String("not a proxy".into()));
        let err = build_client(&bad, false, false, None).err().unwrap();
        assert!(err.contains("Invalid configured proxy"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_single_download_fresh_and_resume_end_to_end() {
        use std::sync::Arc;

        // 场景 1：全新下载（200）
        let dir1 = test_tmp_dir("single-fresh");
        let payload = b"hello world".to_vec();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let body = payload.clone();
        let handle = std::thread::spawn(move || {
            let req = server.recv().unwrap();
            let range = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Range"))
                .map(|h| h.value.as_str().to_string());
            assert_eq!(range, None);
            let _ = req.respond(tiny_http::Response::from_data(body));
        });
        let client = build_client(&Map::new(), false, false, None).unwrap();
        let part = dir1.join("greet.txt.part");
        let (total, completed, speed) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        let cancel = super::super::mirror::CancelToken::new();
        let (out, lm) = run_single_download(
            &client,
            &format!("http://{addr}/greet.txt"),
            &part,
            &HeaderMap::new(),
            total.clone(),
            completed.clone(),
            speed.clone(),
            cancel,
            "greet.txt",
            &dir1,
            super::super::limits::Throttle::unlimited(),
            StallWatchdog::disabled(),
            false,
            false,
            false,
            None,
            (&None, &None),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(out, dir1.join("greet.txt"));
        assert_eq!(fs::read(&out).unwrap(), payload);
        assert_eq!(completed.load(Ordering::Relaxed), 11);
        assert_eq!(total.load(Ordering::Relaxed), 11);
        assert_eq!(speed.load(Ordering::Relaxed), 0);
        assert!(lm.is_none());
        assert!(!part.exists());
        assert!(!super::super::resume_meta::path(&part).exists());
        let _ = fs::remove_dir_all(&dir1);

        // 场景 2：已有 .part（5 字节），服务端 206 返回剩余部分
        let dir2 = test_tmp_dir("single-resume");
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let handle = std::thread::spawn(move || {
            let req = server.recv().unwrap();
            let range = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Range"))
                .map(|h| h.value.as_str().to_string());
            assert_eq!(range.as_deref(), Some("bytes=5-"));
            let resp = tiny_http::Response::from_data(b" world".to_vec())
                .with_status_code(206)
                .with_header(
                    "Content-Range: bytes 5-10/11"
                        .parse::<tiny_http::Header>()
                        .unwrap(),
                );
            let _ = req.respond(resp);
        });
        let part = dir2.join("greet.txt.part");
        fs::write(&part, b"hello").unwrap();
        let (total, completed, speed) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(11)),
            Arc::new(AtomicU64::new(0)),
        );
        let cancel = super::super::mirror::CancelToken::new();
        let (out, _) = run_single_download(
            &client,
            &format!("http://{addr}/greet.txt"),
            &part,
            &HeaderMap::new(),
            total.clone(),
            completed.clone(),
            speed,
            cancel,
            "greet.txt",
            &dir2,
            super::super::limits::Throttle::unlimited(),
            StallWatchdog::disabled(),
            false,
            false,
            false,
            None,
            (&None, &None),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(out, dir2.join("greet.txt"));
        assert_eq!(fs::read(&out).unwrap(), b"hello world");
        assert_eq!(completed.load(Ordering::Relaxed), 11);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn run_single_download_handles_416_complete_and_restarts_when_range_ignored() {
        use std::sync::Arc;

        // 场景 A：.part 已完整，服务端 416 且 Content-Range: bytes */5 → 直接定稿
        let dir = test_tmp_dir("single-416");
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let handle = std::thread::spawn(move || {
            let req = server.recv().unwrap();
            let resp = tiny_http::Response::from_string("")
                .with_status_code(416)
                .with_header(
                    "Content-Range: bytes */5"
                        .parse::<tiny_http::Header>()
                        .unwrap(),
                );
            let _ = req.respond(resp);
        });
        let client = build_client(&Map::new(), false, false, None).unwrap();
        let part = dir.join("done.bin.part");
        fs::write(&part, b"12345").unwrap();
        let (total, completed, speed) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(5)),
            Arc::new(AtomicU64::new(0)),
        );
        let (out, _) = run_single_download(
            &client,
            &format!("http://{addr}/done.bin"),
            &part,
            &HeaderMap::new(),
            total.clone(),
            completed,
            speed,
            super::super::mirror::CancelToken::new(),
            "done.bin",
            &dir,
            super::super::limits::Throttle::unlimited(),
            StallWatchdog::disabled(),
            false,
            false,
            false,
            None,
            (&None, &None),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(out, dir.join("done.bin"));
        assert_eq!(fs::read(&out).unwrap(), b"12345");
        assert_eq!(total.load(Ordering::Relaxed), 5);
        let _ = fs::remove_dir_all(&dir);

        // 场景 B：已有 3 字节 .part，服务端忽略 Range 返回 200 全文 → 截断重写
        let dir = test_tmp_dir("single-ignore-range");
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let handle = std::thread::spawn(move || {
            let req = server.recv().unwrap();
            let _ = req.respond(tiny_http::Response::from_data(b"abcdef".to_vec()));
        });
        let part = dir.join("full.bin.part");
        fs::write(&part, b"stale-bytes").unwrap();
        let (total, completed, speed) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        let (out, _) = run_single_download(
            &client,
            &format!("http://{addr}/full.bin"),
            &part,
            &HeaderMap::new(),
            total,
            completed.clone(),
            speed,
            super::super::mirror::CancelToken::new(),
            "full.bin",
            &dir,
            super::super::limits::Throttle::unlimited(),
            StallWatchdog::disabled(),
            false,
            false,
            false,
            None,
            (&None, &None),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(out, dir.join("full.bin"));
        assert_eq!(fs::read(&out).unwrap(), b"abcdef");
        assert_eq!(completed.load(Ordering::Relaxed), 6);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uri_headers_scope_auth_and_cookies_per_mirror() {
        use reqwest::header::{HeaderValue, AUTHORIZATION, COOKIE};
        let mut base = HeaderMap::new();
        base.insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
        base.insert(COOKIE, HeaderValue::from_static("sid=1"));
        let primary = "https://a.example.com/file";
        let mut options = Map::new();

        // 同源保留 Authorization；跨源去掉
        let cross =
            static_headers_for_uri(&base, "https://mirror.other.net/file", primary, &options);
        assert!(!cross.contains_key(AUTHORIZATION));
        assert!(cross.contains_key(COOKIE));

        // send-auth-to-all-mirrors + https 镜像保留 Authorization
        options.insert("send-auth-to-all-mirrors".into(), Value::Bool(true));
        let shared =
            static_headers_for_uri(&base, "https://mirror.other.net/file", primary, &options);
        assert!(shared.contains_key(AUTHORIZATION));
        let insecure =
            static_headers_for_uri(&base, "http://mirror.other.net/file", primary, &options);
        assert!(!insecure.contains_key(AUTHORIZATION));

        // risuko-cookie-host 作用域外去掉 Cookie，作用域内明文 http 用 risuko-cookie-http 替换
        let mut scoped = Map::new();
        scoped.insert(
            COOKIE_HOST_OPTION.into(),
            Value::String("example.com".into()),
        );
        scoped.insert(
            COOKIE_HTTP_OPTION.into(),
            Value::String("sid=http-fallback".into()),
        );
        let ok_http =
            static_headers_for_uri(&base, "http://sub.example.com/file", primary, &scoped);
        assert_eq!(ok_http.get(COOKIE).unwrap(), "sid=http-fallback");
        let out_of_scope = static_headers_for_uri(&base, "https://evil.net/file", primary, &scoped);
        assert!(!out_of_scope.contains_key(COOKIE));

        // 每镜像 Cookie 覆盖表优先
        let mut per_mirror = Map::new();
        per_mirror.insert(
            COOKIE_MIRRORS_OPTION.into(),
            serde_json::json!({"https://m2.example.com/f": "m=2"}),
        );
        let overridden =
            static_headers_for_uri(&base, "https://m2.example.com/f", primary, &per_mirror);
        assert_eq!(overridden.get(COOKIE).unwrap(), "m=2");

        // mirror headers 批量：首镜像 auth 保留，第二个跨源去掉
        let uris = vec![
            "https://a.example.com/file".to_string(),
            "https://b.example.com/file".to_string(),
        ];
        let list = build_mirror_headers(&uris, &base, &Map::new());
        assert!(list[0].contains_key(AUTHORIZATION));
        assert!(!list[1].contains_key(AUTHORIZATION));
    }

    #[test]
    fn run_http_download_multi_probes_falls_back_to_single_and_uses_next_mirror() {
        use std::sync::Arc;

        let payload = b"hello world from mirror".to_vec();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let body = payload.clone();
        let server_handle = std::thread::spawn(move || {
            let mut served = 0usize;
            while served < 4 {
                let req = match server.recv() {
                    Ok(r) => r,
                    Err(_) => break,
                };
                served += 1;
                if req.url().starts_with("/bad") {
                    let _ =
                        req.respond(tiny_http::Response::from_string("nope").with_status_code(404));
                    continue;
                }
                let range = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Range"))
                    .map(|h| h.value.as_str().to_string());
                match range.as_deref() {
                    Some("bytes=0-0") => {
                        // 探测：声称不支持 Range（返回 200 全文）
                        let _ = req.respond(tiny_http::Response::from_data(body.clone()));
                    }
                    None => {
                        let _ = req.respond(tiny_http::Response::from_data(body.clone()));
                    }
                    _ => {
                        let _ = req.respond(
                            tiny_http::Response::from_string("range?").with_status_code(416),
                        );
                    }
                }
                // 收到两次成功响应后退出（探测 + 单流）
                // 用简单计数不可行，交给外层线程结束前 drop
            }
        });
        let dir = test_tmp_dir("multi-entry");
        let uris = vec![
            format!("http://{addr}/bad/file.bin"),
            format!("http://{addr}/good/file.bin"),
        ];
        let mut options = Map::new();
        options.insert("split".into(), Value::from(2));
        let (total, completed, speed) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        let adopted = Arc::new(super::super::mirror::Mutex::new(None));
        let out = run_http_download_multi(
            &uris,
            dir.to_str().unwrap(),
            "",
            &options,
            total.clone(),
            completed.clone(),
            speed.clone(),
            Arc::new(AtomicU32::new(0)),
            super::super::mirror::CancelToken::new(),
            Arc::new(super::super::limits::RateLimiter::new(0)),
            Arc::new(super::super::limits::RateLimiter::new(0)),
            Vec::new(),
            adopted,
        )
        .unwrap();
        assert_eq!(out, dir.join("file.bin"));
        assert_eq!(fs::read(&out).unwrap(), payload);
        assert_eq!(completed.load(Ordering::Relaxed), payload.len() as u64);
        assert_eq!(total.load(Ordering::Relaxed), payload.len() as u64);
        assert_eq!(speed.load(Ordering::Relaxed), 0);
        let _ = addr;
        server_handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn netrc_auth_applies_basic_credentials_with_guards() {
        use reqwest::header::{HeaderMap, AUTHORIZATION};
        let dir = test_tmp_dir("netrc-auth");
        let netrc_path = dir.join(".netrc");
        fs::write(
            &netrc_path,
            "machine example.com login alice password s3cret\n",
        )
        .unwrap();

        let mut options = Map::new();
        options.insert(
            "netrc-path".into(),
            Value::String(netrc_path.display().to_string()),
        );

        let mut headers = HeaderMap::new();
        apply_netrc_auth(&mut headers, "https://example.com/file.bin", &options);
        let expected = format!(
            "Basic {}",
            super::super::proxy::base64_encode(b"alice:s3cret")
        );
        assert_eq!(headers.get(AUTHORIZATION).unwrap(), expected.as_str());

        // 已有 Authorization 不覆盖
        let mut existing = HeaderMap::new();
        existing.insert(AUTHORIZATION, "Bearer keep".parse().unwrap());
        apply_netrc_auth(&mut existing, "https://example.com/file.bin", &options);
        assert_eq!(existing.get(AUTHORIZATION).unwrap(), "Bearer keep");

        // URL 内嵌用户信息优先转 Basic
        let mut url_auth = HeaderMap::new();
        apply_netrc_auth(&mut url_auth, "https://bob:p%40ss@other.net/f", &options);
        let expected = format!("Basic {}", super::super::proxy::base64_encode(b"bob:p@ss"));
        assert_eq!(url_auth.get(AUTHORIZATION).unwrap(), expected.as_str());

        // no-netrc / risuko-rpc-untrusted 禁用
        let mut disabled = Map::new();
        disabled.insert(
            "netrc-path".into(),
            Value::String(netrc_path.display().to_string()),
        );
        disabled.insert("no-netrc".into(), Value::Bool(true));
        let mut h = HeaderMap::new();
        apply_netrc_auth(&mut h, "https://example.com/f", &disabled);
        assert!(!h.contains_key(AUTHORIZATION));
        let mut untrusted = Map::new();
        untrusted.insert(
            "netrc-path".into(),
            Value::String(netrc_path.display().to_string()),
        );
        untrusted.insert("risuko-rpc-untrusted".into(), Value::Bool(true));
        let mut h = HeaderMap::new();
        apply_netrc_auth(&mut h, "https://example.com/f", &untrusted);
        assert!(!h.contains_key(AUTHORIZATION));

        // HTTP 不采用 default 条目（仅 HTTPS 允许）
        let mut http_only = Map::new();
        http_only.insert(
            "netrc-path".into(),
            Value::String(netrc_path.display().to_string()),
        );
        let mut h = HeaderMap::new();
        apply_netrc_auth(&mut h, "https://other.example.com/f", &http_only);
        assert!(!h.contains_key(AUTHORIZATION));
        let _ = fs::remove_dir_all(&dir);
    }
}
