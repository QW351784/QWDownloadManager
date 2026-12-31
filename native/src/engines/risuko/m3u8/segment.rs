//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/m3u8/segment.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：tokio 并发任务改 std 线程 + mpsc 汇总；reqwest blocking 流式读取；限速换本地 `limits::RateLimiter`/`Throttle`；取消换本地 `mirror::CancelToken`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::decrypt::{decrypt_segment, fetch_decryption_key, iv_from_sequence};
use super::download::RequestHeaders;
use super::parser::Segment;
use crate::engines::risuko::limits::{RateLimiter, Throttle};
use crate::engines::risuko::mirror::CancelToken;
use crate::engines::risuko::util;

const SEGMENT_MAX_RETRIES: u32 = 5;
const MAX_ENCRYPTED_SEGMENT_BYTES: usize = 512 << 20;
const SEGMENT_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const KEY_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const PROGRESS_FILENAME: &str = ".m3u8.progress";

pub struct ProgressState {
    pub completed_indices: HashSet<usize>,
    progress_path: PathBuf,
    append_file: Option<std::fs::File>,
}

impl ProgressState {
    pub fn load(temp_dir: &Path) -> Self {
        let progress_path = temp_dir.join(PROGRESS_FILENAME);
        let completed_indices = if progress_path.exists() {
            std::fs::read_to_string(&progress_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.trim().parse::<usize>().ok())
                .collect()
        } else {
            HashSet::new()
        };
        let append_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&progress_path)
            .ok();
        Self {
            completed_indices,
            progress_path,
            append_file,
        }
    }

    pub fn mark_completed(&mut self, index: usize) {
        if self.completed_indices.insert(index) {
            if let Some(file) = self.append_file.as_mut() {
                let _ = writeln!(file, "{index}");
            }
        }
    }

    pub fn cleanup(&self) {
        let _ = std::fs::remove_file(&self.progress_path);
    }
}

#[derive(Debug)]
enum AttemptError {
    Retryable(String),
    Fatal(String),
    Cancelled,
}

impl AttemptError {
    fn fatal(message: impl Into<String>) -> Self {
        Self::Fatal(message.into())
    }
}

impl From<String> for AttemptError {
    fn from(message: String) -> Self {
        Self::Retryable(message)
    }
}

struct CancelOnDrop(CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn unique_temp_path(output_path: &Path) -> PathBuf {
    static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let mut name = output_path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(format!(".{}.{seq}.tmp", std::process::id()));
    output_path.with_file_name(name)
}

fn write_decrypted_segment(
    out_path: &Path,
    plaintext: &[u8],
    cancel_token: &CancelToken,
) -> Result<(), AttemptError> {
    if cancel_token.is_cancelled() {
        return Err(AttemptError::Cancelled);
    }
    let tmp_path = unique_temp_path(out_path);
    if let Err(e) = std::fs::write(&tmp_path, plaintext) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("Failed to write segment: {e}").into());
    }
    if cancel_token.is_cancelled() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AttemptError::Cancelled);
    }
    if let Err(e) = std::fs::rename(&tmp_path, out_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("Failed to finalize segment: {e}").into());
    }
    Ok(())
}

type KeyCell = Arc<crate::engines::risuko::mirror::Mutex<Option<[u8; 16]>>>;

struct KeyCache {
    entries: HashMap<String, KeyCell>,
}

impl KeyCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn cell(&mut self, key_uri: &str) -> KeyCell {
        self.entries
            .entry(key_uri.to_string())
            .or_insert_with(|| Arc::new(crate::engines::risuko::mirror::Mutex::new(None)))
            .clone()
    }
}

/// 每个密钥 URI 独立加锁，只抓取一次；慢密钥不会阻塞其他密钥。
fn key_from_cell<F>(cell: &KeyCell, fetch: F) -> Result<[u8; 16], String>
where
    F: FnOnce() -> Result<[u8; 16], String>,
{
    let mut guard = cell.lock();
    if let Some(key) = *guard {
        return Ok(key);
    }
    let key = fetch()?;
    *guard = Some(key);
    Ok(key)
}

pub type SharedProgress = Arc<std::sync::Mutex<ProgressState>>;

pub fn cleanup_progress(progress: &SharedProgress) {
    progress.lock().unwrap_or_else(|e| e.into_inner()).cleanup();
}

struct SegmentStats {
    done_segments: AtomicU64,
    done_bytes: AtomicU64,
}

impl SegmentStats {
    fn record(&self, bytes: u64, total_segments: u64) -> u64 {
        let done_bytes = self.done_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let done_segments = self.done_segments.fetch_add(1, Ordering::Relaxed) + 1;
        estimate_total(done_bytes, done_segments, total_segments)
    }
}

fn estimate_total(done_bytes: u64, done_segments: u64, total_segments: u64) -> u64 {
    if done_segments == 0 {
        return 0;
    }
    let estimate = u128::from(done_bytes) * u128::from(total_segments) / u128::from(done_segments);
    u64::try_from(estimate).unwrap_or(u64::MAX)
}

struct SegmentCtx {
    client: reqwest::blocking::Client,
    headers: RequestHeaders,
    throttle: Throttle,
    key_cache: crate::engines::risuko::mirror::Mutex<KeyCache>,
    total: Arc<AtomicU64>,
    completed: Arc<AtomicU64>,
    connections: Arc<AtomicU32>,
    stats: SegmentStats,
    progress: SharedProgress,
    total_segments: u64,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn download_segments(
    segments: &[Segment],
    media_sequence: u64,
    temp_dir: &Path,
    client: &reqwest::blocking::Client,
    headers: &RequestHeaders,
    total: Arc<AtomicU64>,
    completed: Arc<AtomicU64>,
    connections: Arc<AtomicU32>,
    cancel_token: CancelToken,
    global_limiter: Arc<RateLimiter>,
    task_limiter: Arc<RateLimiter>,
    max_concurrent: usize,
) -> Result<(Vec<PathBuf>, SharedProgress), String> {
    std::fs::create_dir_all(temp_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;

    let progress = ProgressState::load(temp_dir);

    let segment_paths: Vec<PathBuf> = (0..segments.len())
        .map(|i| temp_dir.join(format!("seg_{i:06}.ts")))
        .collect();

    let total_segments = segments.len() as u64;
    let stats = SegmentStats {
        done_segments: AtomicU64::new(0),
        done_bytes: AtomicU64::new(0),
    };
    let mut resumed_bytes: u64 = 0;
    let mut pending: VecDeque<usize> = VecDeque::new();
    for (index, seg_path) in segment_paths.iter().enumerate() {
        let done = progress.completed_indices.contains(&index);
        match done.then(|| std::fs::metadata(seg_path).ok()).flatten() {
            Some(meta) => {
                resumed_bytes += meta.len();
                stats.done_segments.fetch_add(1, Ordering::Relaxed);
                stats.done_bytes.fetch_add(meta.len(), Ordering::Relaxed);
            }
            None => pending.push_back(index),
        }
    }
    completed.store(resumed_bytes, Ordering::Relaxed);
    let resumed_estimate = estimate_total(
        stats.done_bytes.load(Ordering::Relaxed),
        stats.done_segments.load(Ordering::Relaxed),
        total_segments,
    );
    if resumed_estimate > 0 {
        total.store(resumed_estimate, Ordering::Relaxed);
    }

    let ctx = Arc::new(SegmentCtx {
        client: client.clone(),
        headers: headers.clone(),
        throttle: Throttle::new(global_limiter, task_limiter),
        key_cache: crate::engines::risuko::mirror::Mutex::new(KeyCache::new()),
        total,
        completed,
        connections,
        stats,
        progress: Arc::new(std::sync::Mutex::new(progress)),
        total_segments,
    });

    let run_cancel = cancel_token.child_token();
    let _cancel_guard = CancelOnDrop(run_cancel.clone());

    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let mut handles: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut active: usize = 0;

    let result = loop {
        if run_cancel.is_cancelled() {
            break Err("cancelled".to_string());
        }
        while active < max_concurrent.max(1) {
            let Some(index) = pending.pop_front() else {
                break;
            };
            let ctx_worker = ctx.clone();
            let segment = segments[index].clone();
            let seg_path = segment_paths[index].clone();
            // EXT-X-MAP 初始化分段不占媒体序号；加密分段无显式 IV 时仍按首个媒体分段序号派生。
            let media_index = segments[..index].iter().filter(|s| !s.is_init).count() as u64;
            let seq = media_sequence + media_index;
            let worker_cancel = run_cancel.clone();
            let tx_worker = tx.clone();
            let handle = thread::spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    ctx_worker.connections.fetch_add(1, Ordering::Relaxed);
                    let result = download_single_segment(
                        &ctx_worker,
                        &segment,
                        seq,
                        &seg_path,
                        &worker_cancel,
                    );
                    ctx_worker.connections.fetch_sub(1, Ordering::Relaxed);
                    let bytes = result?;
                    let estimate = ctx_worker.stats.record(bytes, ctx_worker.total_segments);
                    ctx_worker.total.store(
                        estimate.max(ctx_worker.completed.load(Ordering::Relaxed)),
                        Ordering::Relaxed,
                    );
                    ctx_worker
                        .progress
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .mark_completed(index);
                    Ok(())
                }));
                let _ = tx_worker.send(match outcome {
                    Ok(r) => r,
                    Err(_) => Err("Segment task panicked".to_string()),
                });
            });
            handles.push(handle);
            active += 1;
        }
        if active == 0 {
            break Ok(());
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(())) => {
                active -= 1;
            }
            Ok(Err(e)) => {
                active -= 1;
                if e == "cancelled" {
                    break Err("cancelled".to_string());
                }
                if e.starts_with("Segment task panicked") {
                    cancel_token.cancel();
                } else {
                    cancel_token.cancel();
                }
                break Err(e);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if run_cancel.is_cancelled() {
                    break Err("cancelled".to_string());
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err("Segment worker channel disconnected".to_string());
            }
        }
        if run_cancel.is_cancelled() {
            break Err("cancelled".to_string());
        }
    };

    // 失败/取消：通知所有在飞线程并等它们退出。
    if result.is_err() {
        run_cancel.cancel();
        cancel_token.cancel();
    }
    for handle in handles {
        let _ = handle.join();
    }
    let _ = tx;

    result.map(|()| (segment_paths, ctx.progress.clone()))
}

fn cancel_and_drain(cancel_token: &CancelToken, handles: &mut Vec<thread::JoinHandle<()>>) {
    cancel_token.cancel();
    while let Some(handle) = handles.pop() {
        let _ = handle.join();
    }
}

fn sleep_cancelable(delay: Duration, cancel_token: &CancelToken) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        if cancel_token.is_cancelled() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

fn download_single_segment(
    ctx: &SegmentCtx,
    segment: &Segment,
    sequence_number: u64,
    output_path: &Path,
    cancel_token: &CancelToken,
) -> Result<u64, String> {
    let mut retries = 0;

    loop {
        if cancel_token.is_cancelled() {
            return Err("cancelled".to_string());
        }
        let mut added: u64 = 0;
        match attempt_segment_download(
            ctx,
            segment,
            sequence_number,
            output_path,
            &mut added,
            cancel_token,
        ) {
            Ok(bytes) => {
                util::atomic_saturating_sub(&ctx.completed, added);
                ctx.completed.fetch_add(bytes, Ordering::Relaxed);
                return Ok(bytes);
            }
            Err(AttemptError::Cancelled) => {
                util::atomic_saturating_sub(&ctx.completed, added);
                return Err("cancelled".to_string());
            }
            Err(AttemptError::Fatal(message)) => {
                util::atomic_saturating_sub(&ctx.completed, added);
                return Err(format!("Segment {} failed: {message}", segment.url));
            }
            Err(AttemptError::Retryable(message)) => {
                util::atomic_saturating_sub(&ctx.completed, added);
                retries += 1;
                if retries >= SEGMENT_MAX_RETRIES {
                    return Err(format!(
                        "Segment {} failed after {SEGMENT_MAX_RETRIES} retries: {message}",
                        segment.url
                    ));
                }
                let delay = Duration::from_millis(500 * 2u64.pow(retries - 1));
                if !sleep_cancelable(delay, cancel_token) {
                    return Err("cancelled".to_string());
                }
            }
        }
    }
}

fn expected_body_len(remaining: Option<u64>, content_length: Option<u64>) -> u64 {
    match (remaining, content_length) {
        (Some(left), Some(len)) => left.min(len),
        (Some(left), None) => left,
        (None, len) => len.unwrap_or(0),
    }
}

fn encrypted_segment_too_large() -> AttemptError {
    AttemptError::fatal(format!(
        "Encrypted segment exceeds {} MiB",
        MAX_ENCRYPTED_SEGMENT_BYTES >> 20
    ))
}

fn attempt_segment_download(
    ctx: &SegmentCtx,
    segment: &Segment,
    sequence_number: u64,
    output_path: &Path,
    added: &mut u64,
    cancel_token: &CancelToken,
) -> Result<u64, AttemptError> {
    if cancel_token.is_cancelled() {
        return Err(AttemptError::Cancelled);
    }

    let client = &ctx.client;
    let mut request = client
        .get(&segment.url)
        .headers(ctx.headers.for_url(&segment.url))
        .timeout(SEGMENT_IDLE_TIMEOUT);

    let mut ranged: Option<(u64, u64)> = None;
    if let Some(ref br) = segment.byte_range {
        if br.length > 0 {
            let end = br.offset.saturating_add(br.length).saturating_sub(1);
            request = request.header("Range", format!("bytes={}-{}", br.offset, end));
            ranged = Some((br.offset, br.length));
        }
    }

    let mut resp = request
        .send()
        .map_err(|e| format!("Segment request failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Segment HTTP {}", resp.status()).into());
    }

    let mut remaining: Option<u64> = None;
    if let Some((offset, length)) = ranged {
        if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            if offset != 0 {
                return Err(AttemptError::fatal(format!(
                    "Segment server ignored Range ({})",
                    resp.status()
                )));
            }
            remaining = Some(length);
        }
    }

    let encryption = segment
        .encryption
        .as_ref()
        .filter(|enc| enc.method == "AES-128");

    let expected = expected_body_len(remaining, resp.content_length());
    if encryption.is_some() && expected > MAX_ENCRYPTED_SEGMENT_BYTES as u64 {
        return Err(encrypted_segment_too_large());
    }
    let capacity = expected.min(64 << 20) as usize;
    let mut file = if encryption.is_none() {
        if cancel_token.is_cancelled() {
            return Err(AttemptError::Cancelled);
        }
        Some(std::io::BufWriter::with_capacity(
            256 * 1024,
            std::fs::File::create(output_path)
                .map_err(|e| format!("Failed to create segment file: {e}"))?,
        ))
    } else {
        None
    };
    let mut ciphertext: Vec<u8> = if encryption.is_some() {
        Vec::with_capacity(capacity)
    } else {
        Vec::new()
    };
    let mut bytes_written: u64 = 0;
    let mut buf = [0u8; 64 * 1024];

    loop {
        if cancel_token.is_cancelled() {
            return Err(AttemptError::Cancelled);
        }
        let n = resp
            .read(&mut buf)
            .map_err(|e| format!("Failed to read segment body: {e}"))?;
        if n == 0 {
            break;
        }
        let mut chunk = &buf[..n];
        if let Some(left) = remaining.as_mut() {
            let keep = chunk
                .len()
                .min(usize::try_from(*left).unwrap_or(usize::MAX));
            chunk = &chunk[..keep];
            *left -= keep as u64;
        }
        let len = chunk.len();
        if cancel_token.is_cancelled() {
            return Err(AttemptError::Cancelled);
        }
        ctx.throttle.acquire(len);
        if cancel_token.is_cancelled() {
            return Err(AttemptError::Cancelled);
        }

        if encryption.is_some() {
            if ciphertext.len() + len > MAX_ENCRYPTED_SEGMENT_BYTES {
                return Err(encrypted_segment_too_large());
            }
            ciphertext.extend_from_slice(chunk);
        } else if let Some(ref mut writer) = file {
            writer
                .write_all(chunk)
                .map_err(|e| format!("Failed to write segment: {e}"))?;
            bytes_written += len as u64;
        }
        ctx.completed.fetch_add(len as u64, Ordering::Relaxed);
        *added += len as u64;
        if remaining == Some(0) {
            break;
        }
    }

    if let Some(enc) = encryption {
        if cancel_token.is_cancelled() {
            return Err(AttemptError::Cancelled);
        }
        let cell = ctx.key_cache.lock().cell(&enc.key_uri);
        let key = key_from_cell(&cell, || {
            fetch_decryption_key(&enc.key_uri, client, &ctx.headers)
        })?;
        let iv = match &enc.iv {
            Some(iv_bytes) => {
                let mut iv = [0u8; 16];
                let len = iv_bytes.len().min(16);
                iv[16 - len..].copy_from_slice(&iv_bytes[..len]);
                iv
            }
            None => iv_from_sequence(sequence_number),
        };
        if cancel_token.is_cancelled() {
            return Err(AttemptError::Cancelled);
        }
        let plaintext = decrypt_segment(ciphertext, &key, &iv)?;
        if cancel_token.is_cancelled() {
            return Err(AttemptError::Cancelled);
        }
        write_decrypted_segment(output_path, &plaintext, cancel_token)?;
        bytes_written = plaintext.len() as u64;
    } else if let Some(mut writer) = file {
        writer
            .flush()
            .map_err(|e| format!("Failed to flush segment: {e}"))?;
    }

    Ok(bytes_written)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "risuko-seg-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn total_estimate_scales_mean_segment_size() {
        assert_eq!(estimate_total(0, 0, 10), 0);
        assert_eq!(estimate_total(300, 3, 10), 1000);
        assert_eq!(estimate_total(u64::MAX, 1, 4), u64::MAX);
    }

    fn serve_ok_head(content_length: u64) -> (u16, Arc<AtomicU32>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(AtomicU32::new(0));
        let counter = requests.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                counter.fetch_add(1, Ordering::SeqCst);
                thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let head =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {content_length}\r\n\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    thread::sleep(Duration::from_secs(120));
                });
            }
        });
        (port, requests)
    }

    fn fail_one_segment(segment: Segment) -> String {
        let dir = TempDir::new();
        let headers = RequestHeaders::new(&serde_json::Map::new(), &segment.url);
        let result = download_segments(
            &[segment],
            0,
            dir.path(),
            &reqwest::blocking::Client::builder().build().unwrap(),
            &headers,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU32::new(0)),
            CancelToken::new(),
            Arc::new(RateLimiter::new(0)),
            Arc::new(RateLimiter::new(0)),
            1,
        );
        result.err().expect("the segment must fail")
    }

    #[test]
    fn an_oversized_encrypted_segment_fails_at_once_without_retries() {
        let (port, requests) = serve_ok_head(MAX_ENCRYPTED_SEGMENT_BYTES as u64 + 1);
        let message = fail_one_segment(Segment {
            url: format!("http://127.0.0.1:{port}/seg.ts"),
            byte_range: None,
            encryption: Some(super::super::parser::EncryptionInfo {
                method: "AES-128".into(),
                key_uri: format!("http://127.0.0.1:{port}/key"),
                iv: None,
            }),
            is_init: false,
        });
        assert!(message.contains("exceeds 512 MiB"), "{message}");
        assert!(!message.contains("retries"), "{message}");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_server_that_ignores_a_mid_file_range_fails_at_once() {
        let (port, requests) = serve_ok_head(4096);
        let message = fail_one_segment(Segment {
            url: format!("http://127.0.0.1:{port}/seg.ts"),
            byte_range: Some(super::super::parser::ByteRange {
                length: 1024,
                offset: 2048,
            }),
            encryption: None,
            is_init: false,
        });
        assert!(message.contains("ignored Range"), "{message}");
        assert!(!message.contains("retries"), "{message}");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_server_that_ignores_range_is_judged_by_the_requested_length() {
        let whole_file = 600 << 20;
        assert_eq!(expected_body_len(Some(1000), Some(whole_file)), 1000);
        assert_eq!(expected_body_len(Some(1000), None), 1000);
        assert_eq!(expected_body_len(None, Some(whole_file)), whole_file);
        assert_eq!(expected_body_len(None, None), 0);
    }

    #[test]
    fn sub_saturating_never_underflows() {
        let counter = AtomicU64::new(5);
        util::atomic_saturating_sub(&counter, 9);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn write_decrypted_segment_skips_output_when_cancelled() {
        let dir = TempDir::new();
        let seg_path = dir.path().join("seg_000000.ts");
        std::fs::write(&seg_path, b"new-attempt-data").unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();

        let result = write_decrypted_segment(&seg_path, b"stale-data", &cancel);
        assert!(matches!(result, Err(AttemptError::Cancelled)));
        assert_eq!(std::fs::read(&seg_path).unwrap(), b"new-attempt-data");
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn write_decrypted_segment_replaces_atomically_when_not_cancelled() {
        let dir = TempDir::new();
        let seg_path = dir.path().join("seg_000000.ts");
        std::fs::write(&seg_path, b"old-data").unwrap();
        let cancel = CancelToken::new();

        write_decrypted_segment(&seg_path, b"fresh-data", &cancel).unwrap();
        assert_eq!(std::fs::read(&seg_path).unwrap(), b"fresh-data");
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn a_key_is_fetched_once_for_concurrent_segments() {
        let cache = Arc::new(crate::engines::risuko::mirror::Mutex::new(KeyCache::new()));
        let calls = Arc::new(AtomicU32::new(0));
        let cell = cache.lock().cell("http://keys.test/k");
        let mut handles = Vec::new();
        for _ in 0..2 {
            let cell = cell.clone();
            let calls = calls.clone();
            handles.push(thread::spawn(move || {
                key_from_cell(&cell, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(20));
                    Ok([3u8; 16])
                })
            }));
        }
        for h in handles {
            assert_eq!(h.join().unwrap().unwrap(), [3u8; 16]);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_slow_key_does_not_block_another_key() {
        let cache = Arc::new(crate::engines::risuko::mirror::Mutex::new(KeyCache::new()));
        let slow_cell = cache.lock().cell("http://keys.test/slow");
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let slow = thread::spawn(move || {
            key_from_cell(&slow_cell, || {
                let _ = release_rx.recv();
                Ok([1u8; 16])
            })
        });
        let fast_cell = cache.lock().cell("http://keys.test/fast");
        let key = key_from_cell(&fast_cell, || Ok([9u8; 16])).unwrap();
        assert_eq!(key, [9u8; 16]);
        let _ = release_tx.send(());
        assert_eq!(slow.join().unwrap().unwrap(), [1u8; 16]);
    }

    #[test]
    fn cancel_and_drain_joins_in_flight_threads_before_returning() {
        use std::sync::atomic::AtomicBool;
        let cancel = CancelToken::new();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker_finished = finished.clone();
        let mut handles = vec![thread::spawn(move || {
            while !worker_cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(30));
            worker_finished.store(true, Ordering::SeqCst);
        })];
        cancel_and_drain(&cancel, &mut handles);
        assert!(finished.load(Ordering::SeqCst));
    }
}
