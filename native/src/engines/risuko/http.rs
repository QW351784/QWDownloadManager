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
use std::sync::atomic::Ordering;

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
}
