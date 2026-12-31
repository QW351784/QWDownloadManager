//! Gopeed HTTP Range 分段下载：慢启动扩连、工作窃取、Range 校验与单流降级。
//!
//! 对应上游 `internal/protocol/http/fetcher.go` 的 `downloadLoop` /
//! `startResolveDownload` / `expandConnections` / `startWorker` / `runConnection`
//! 以及 `downloadChunkOnce` 的 Range 主路径。Go 的 goroutine + context 在这里
//! 表达为「一条连接一个线程 + 共享分片状态 + 停止标志」，分片切分规则、边界
//! 截断、慢启动批次和窃取阈值与上游一致。
//!
//! 上游：https://github.com/GopeedLab/gopeed（GPL-3.0），保留上游版权。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::engines::gopeed::response::HttpResponse;
use reqwest::header::CONTENT_RANGE;

use crate::engines::gopeed::base::Request;
use crate::engines::gopeed::checksum::verify_checksum;
use crate::engines::gopeed::fetcher::{
    SlowStartController, CONN_READ_BUFFER_SIZE, READ_TIMEOUT, STEAL_MIN_CHUNK_SIZE,
};
use crate::engines::gopeed::helper::validate_range_response;
use crate::engines::gopeed::http::{format_range_header, Config, RequestError};
use crate::engines::gopeed::prefetch::Prefetch;
use crate::engines::gopeed::resolve::{build_client, send_once};
use crate::engines::gopeed::resume::{
    remove_snapshot, save_snapshot, RangeSpan, ResumeSnapshot, SNAPSHOT_VERSION,
};
use crate::engines::gopeed::start::{
    Progress, StartError, StartOptions, StartOutcome, ERR_INCOMPLETE_RESPONSE,
};
use crate::engines::timeout_reader::TimeoutReader;

pub const ERR_RANGE_REQUEST_IGNORED: &str = "server ignored HTTP range request";

/// 一批连接等待首个响应的上限；与响应头超时同量级，留出建连余量。
const BATCH_READY_TIMEOUT: Duration = Duration::from_secs(45);
/// 每批连接拿到响应头后先停在这里，等协调线程完成下一批切分再放开读。
/// 上游靠 goroutine 调度天然拿到这个顺序；线程模型里显式表达成一道闸门。
const GATE_TIMEOUT: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug)]
struct ChunkState {
    begin: i64,
    /// `None` 表示开放式区间，总长度尚未由 Content-Range 揭示。
    end: Option<i64>,
    downloaded: i64,
    /// 已从响应读出并交给 WriteAt、但尚未落盘完成的字节；`remain` 必须排除
    /// 这些在途字节，避免并发切分/接管把同一段再分给另一条连接。
    pending: i64,
}

impl ChunkState {
    fn remain(&self) -> i64 {
        match self.end {
            Some(end) => end - self.begin + 1 - self.downloaded - self.pending,
            None => i64::MAX,
        }
    }
}

/// 上游 `connection` 在本实现里的最小状态：分片 + 是否已退出。
struct Conn {
    id: usize,
    chunk: Mutex<ChunkState>,
    done: AtomicBool,
}

impl Conn {
    fn snapshot(&self) -> ChunkState {
        *self.chunk.lock().unwrap()
    }

    #[allow(dead_code)]
    fn remain(&self) -> i64 {
        self.snapshot().remain()
    }
}

struct Job {
    base: Request,
    url: String,
    /// 上游 `redirectNoReferer`：Range 连接复用缓存重定向 URL 时删掉 `Referer`。
    redirect_no_referer: bool,
    path: PathBuf,
    /// 0 表示总长度未知。
    total: AtomicI64,
    /// Resolve 预取已写入目标文件的前缀长度；Range 连接从这里开始。
    start_offset: i64,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    /// 上游 `c.Config.UserAgent`，每个连接请求都要带上。
    user_agent: String,
    /// 上游 `rangeValidatorPinned`：已有预取前缀时钉住校验器，
    /// 每个 Range 请求带 `If-Range`，资源变化就退回整份 200。
    if_range: String,
    stop: AtomicBool,
    /// 本次 Start 是否仍按 Range 模式进行；单流降级后置 false。
    range_mode: AtomicBool,
    /// 已经降级为顺序流（由 0 号连接消费整份响应体）。
    sequential: AtomicBool,
    error: Mutex<Option<String>>,
    conns: Mutex<Vec<Arc<Conn>>>,
    remaining: AtomicUsize,
    finished: Mutex<bool>,
    finished_cv: Condvar,
    max_retries: i64,
    /// 上游 `resolveFallback`：Resolve 响应体仍在后台预取，首个 Range 请求
    /// 验证通过后才停止并接管；接管前预取继续推进。
    prefetch: Mutex<Option<Prefetch>>,
    fallback: AtomicBool,
    /// 正在停止/复制预取并改写连接进度；期间禁止写续传快照。
    takeover: AtomicBool,
}

impl Job {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst) || self.cancelled.load(Ordering::SeqCst)
    }

    fn size(&self) -> i64 {
        self.total.load(Ordering::SeqCst)
    }

    fn conn_count(&self) -> usize {
        self.conns.lock().unwrap().len()
    }

    fn fail(&self, message: impl Into<String>) {
        let mut error = self.error.lock().unwrap();
        if error.is_none() {
            *error = Some(message.into());
        }
        drop(error);
        self.stop.store(true, Ordering::SeqCst);
    }

    fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    fn has_error(&self) -> bool {
        self.error.lock().unwrap().is_some()
    }

    fn confirm_size(&self, total: i64) {
        if total > 0 && self.total.swap(total, Ordering::SeqCst) != total {
            self.progress.total.store(total, Ordering::SeqCst);
        }
    }

    fn all_done(&self) -> bool {
        self.conns
            .lock()
            .unwrap()
            .iter()
            .all(|conn| conn.done.load(Ordering::SeqCst))
    }

    fn prefetch_size(&self) -> i64 {
        self.prefetch
            .lock()
            .unwrap()
            .as_ref()
            .map(|prefetch| prefetch.prefetched())
            .unwrap_or(0)
    }

    fn prefetch_done(&self) -> bool {
        self.prefetch
            .lock()
            .unwrap()
            .as_ref()
            .map(|prefetch| prefetch.is_done())
            .unwrap_or(true)
    }

    fn prefetch_failed(&self) -> bool {
        self.prefetch
            .lock()
            .unwrap()
            .as_ref()
            .map(|prefetch| prefetch.has_error())
            .unwrap_or(false)
    }

    fn fallback_active(&self) -> bool {
        self.fallback.load(Ordering::SeqCst)
    }

    /// 上游 `stopPrefetchAndCopyData`：停止预取并把已读前缀写入目标文件。
    fn stop_prefetch_and_copy(&self) -> Result<i64, String> {
        let prefetch = self.prefetch.lock().unwrap().take();
        match prefetch {
            Some(prefetch) => prefetch.finish(&self.path),
            None => Ok(0),
        }
    }

    /// 放弃仍存活的预取（只清理临时文件）。
    fn discard_prefetch(&self) {
        let prefetch = self.prefetch.lock().unwrap().take();
        drop(prefetch);
    }

    /// 上游 `commitResolveTakeover`：首个 Range 响应校验通过后，停止仍在
    /// 读取的 Resolve 响应并复制前缀；预取在请求期间可能已经越过
    /// `requested_start`，返回需要从 Range 响应体丢弃的重叠字节数。
    fn commit_resolve_takeover(
        &self,
        conn: &Arc<Conn>,
        requested_start: i64,
    ) -> Result<i64, StartError> {
        if conn.id != 0 || !self.fallback.swap(false, Ordering::SeqCst) {
            return Ok(0);
        }
        self.takeover.store(true, Ordering::SeqCst);
        let result = (|| {
            let prefetched = self
                .stop_prefetch_and_copy()
                .map_err(|error| StartError::retryable(format!("copy prefetched data: {error}")))?;
            let total = self.size();
            if prefetched < requested_start || (total > 0 && prefetched > total) {
                return Err(StartError::retryable(format!(
                    "resolve prefetch advanced to invalid offset {prefetched} for range start {requested_start}"
                )));
            }
            let overlap = prefetched - requested_start;
            {
                let mut chunk = conn.chunk.lock().unwrap();
                chunk.downloaded = prefetched - chunk.begin;
            }
            self.progress.downloaded.store(prefetched, Ordering::SeqCst);
            self.progress.set_prefetched(prefetched);
            self.progress.set_downloaded(conn.id, prefetched);
            Ok(overlap)
        })();
        self.takeover.store(false, Ordering::SeqCst);
        result
    }

    /// 预取在接管前失败/被丢弃：前缀从未写入目标文件，首个连接必须从
    /// 字节 0 重新开始（对应上游清理预取后重置 resolveDataPos）。
    fn reset_after_prefetch_failure(&self, conn: &Arc<Conn>) {
        let known_size = self.size();
        {
            let mut chunk = conn.chunk.lock().unwrap();
            chunk.begin = 0;
            chunk.downloaded = 0;
            chunk.pending = 0;
            if known_size > 0 {
                chunk.end = Some(known_size - 1);
            }
        }
        self.progress.downloaded.store(0, Ordering::SeqCst);
        self.progress.set_prefetched(0);
        self.progress.set_downloaded(conn.id, 0);
    }

    /// 上游 `completeFromResolveFallback`：首个 Range 请求无法接管时，改由
    /// 原始整份 Resolve 响应收尾（已完整读入临时文件才可接管）。
    fn complete_from_resolve_fallback(&self, conn: &Arc<Conn>) -> Result<bool, StartError> {
        if conn.id != 0 || !self.fallback_active() {
            return Ok(false);
        }
        let known_size = self.size();
        if !self.prefetch_done() {
            return Ok(false);
        }
        if self.prefetch_failed() {
            let _ = self.fallback.swap(false, Ordering::SeqCst);
            self.discard_prefetch();
            self.reset_after_prefetch_failure(conn);
            return Ok(false);
        }
        let prefetched = self.prefetch_size();
        if prefetched <= 0 || (known_size > 0 && prefetched != known_size) {
            return Ok(false);
        }
        if !self.fallback.swap(false, Ordering::SeqCst) {
            return Ok(false);
        }
        self.takeover.store(true, Ordering::SeqCst);
        let result = (|| {
            let copied = self
                .stop_prefetch_and_copy()
                .map_err(|error| StartError::retryable(format!("copy prefetched data: {error}")))?;
            if known_size > 0 && copied != known_size {
                return Ok(false);
            }
            self.range_mode.store(false, Ordering::SeqCst);
            if known_size <= 0 {
                self.confirm_size(copied);
            }
            {
                let mut chunk = conn.chunk.lock().unwrap();
                chunk.begin = 0;
                chunk.end = Some(copied - 1);
                chunk.downloaded = copied;
                chunk.pending = 0;
            }
            self.progress.downloaded.store(copied, Ordering::SeqCst);
            self.progress.set_prefetched(copied);
            self.progress.set_downloaded(conn.id, copied);
            Ok(true)
        })();
        self.takeover.store(false, Ordering::SeqCst);
        result
    }

    fn conn_finished(&self) {
        let left = self.remaining.fetch_sub(1, Ordering::SeqCst) - 1;
        if left == 0 {
            let mut finished = self.finished.lock().unwrap();
            *finished = true;
            self.finished_cv.notify_all();
        }
    }
}

/// 保证每批连接在首请求有结果（成功或失败）后通知协调线程一次。
struct ReadySignal {
    tx: Option<Sender<usize>>,
    id: usize,
}

impl ReadySignal {
    fn fire(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(self.id);
        }
    }
}

impl Drop for ReadySignal {
    fn drop(&mut self) {
        self.fire();
    }
}

/// Range 模式入口：按慢启动批次启动连接，全部结束后校验完整性。
pub fn start_ranges(
    req: &Request,
    meta: &crate::engines::gopeed::resolve::ResolveMeta,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
) -> Result<StartOutcome, StartError> {
    start_ranges_with_options(
        req,
        meta,
        config,
        target,
        progress,
        cancelled,
        &StartOptions::default(),
    )
}

pub fn start_ranges_with_options(
    req: &Request,
    meta: &crate::engines::gopeed::resolve::ResolveMeta,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    options: &StartOptions,
) -> Result<StartOutcome, StartError> {
    start_ranges_at(req, meta, config, target, progress, cancelled, options, 0)
}

/// 带 Resolve 预取前缀的 Range 入口：`start_offset` 之前的字节已在目标文件里。
pub fn start_ranges_at(
    req: &Request,
    meta: &crate::engines::gopeed::resolve::ResolveMeta,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    options: &StartOptions,
    start_offset: i64,
) -> Result<StartOutcome, StartError> {
    let result = start_ranges_inner(
        req,
        meta,
        config,
        target,
        progress,
        cancelled,
        options,
        start_offset,
        None,
        None,
    );
    // 上游 downloadLoop 的 defer：结束时按 UseServerCtime 回写文件时间。
    crate::engines::gopeed::start::apply_server_ctime(config, meta, target);
    result
}

/// 带仍在运行的 Resolve 预取的 Range 入口：首个 Range 响应验证通过后
/// 才停止并接管预取前缀，期间预取继续推进（上游 `resolveFallback`）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_ranges_takeover(
    req: &Request,
    meta: &crate::engines::gopeed::resolve::ResolveMeta,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    options: &StartOptions,
    prefetch: Option<Prefetch>,
) -> Result<StartOutcome, StartError> {
    let result = start_ranges_inner(
        req, meta, config, target, progress, cancelled, options, 0, None, prefetch,
    );
    crate::engines::gopeed::start::apply_server_ctime(config, meta, target);
    result
}

/// 跨进程续传入口：按 `.gopeed` 快照里的剩余区间恢复连接，对应上游
/// `Restore` 后重新 `Start`（校验器已由调用方核对一致）。
#[allow(clippy::too_many_arguments)]
pub fn start_ranges_resume(
    req: &Request,
    meta: &crate::engines::gopeed::resolve::ResolveMeta,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    options: &StartOptions,
    snapshot: ResumeSnapshot,
) -> Result<StartOutcome, StartError> {
    let result = start_ranges_inner(
        req,
        meta,
        config,
        target,
        progress,
        cancelled,
        options,
        0,
        Some(snapshot),
        None,
    );
    crate::engines::gopeed::start::apply_server_ctime(config, meta, target);
    result
}

#[allow(clippy::too_many_arguments)]
fn start_ranges_inner(
    req: &Request,
    meta: &crate::engines::gopeed::resolve::ResolveMeta,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    options: &StartOptions,
    start_offset: i64,
    resume: Option<ResumeSnapshot>,
    prefetch: Option<Prefetch>,
) -> Result<StartOutcome, StartError> {
    let size = meta.resource.size.max(0);
    let start_offset = start_offset.max(0);
    let resume = resume.filter(|snapshot| {
        snapshot.is_valid()
            && snapshot.size == size
            && !snapshot.validator.is_empty()
            && snapshot.validator == meta.if_range
            && start_offset == 0
    });
    let mut prefetch = prefetch;
    let mut prefetch_live = prefetch.is_some();
    let mut start_offset = if let Some(prefetch) = &prefetch {
        prefetch.prefetched().max(0)
    } else {
        start_offset
    };
    // 上游 `resolveComplete`：预取在 Start 之前已经覆盖整份文件时立即停止、
    // 复制并走无连接收尾；若复制失败则从 0 重新分段，不能信任未落盘前缀。
    if size > 0 && start_offset >= size {
        if let Some(prefetch) = prefetch.take() {
            match prefetch.finish(target) {
                Ok(copied) => start_offset = copied,
                Err(_) => start_offset = 0,
            }
            prefetch_live = false;
        }
    }
    progress.total.store(size, Ordering::SeqCst);
    let initial_downloaded = match &resume {
        Some(snapshot) => snapshot.downloaded(),
        None => start_offset,
    };
    progress
        .downloaded
        .store(initial_downloaded, Ordering::SeqCst);
    progress.set_prefetched(initial_downloaded);

    if let Some(snapshot) = &resume {
        if snapshot.ranges.is_empty() && size > 0 {
            // 剩余区间为空：文件已经完整，直接校验收尾。
            progress.downloaded.store(size, Ordering::SeqCst);
            verify_checksum(target, options.checksum.as_ref()).map_err(StartError::checksum)?;
            remove_snapshot(target);
            progress.finish();
            return Ok(StartOutcome {
                downloaded: size,
                size,
                attempts: 1,
                connections: 0,
            });
        }
    }

    if size > 0 && start_offset >= size {
        // 预取已经把整份文件写完：无需再开连接，直接收尾校验。
        verify_checksum(target, options.checksum.as_ref()).map_err(StartError::checksum)?;
        progress.finish();
        return Ok(StartOutcome {
            downloaded: size,
            size,
            attempts: 1,
            connections: 0,
        });
    }

    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| StartError::retryable(format!("create target dir: {error}")))?;
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(resume.is_none() && (start_offset == 0 || prefetch_live))
        .open(target)
        .map_err(|error| StartError::retryable(format!("open target file: {error}")))?;
    // 已知大小先按上游 `Touch` 预分配，避免多线程写尾部时反复扩文件。
    if size > 0 {
        file.set_len(size as u64)
            .map_err(|error| StartError::retryable(format!("resize target file: {error}")))?;
    }
    drop(file);

    let connections = (config.connections.max(1) as usize).max(1);
    let job = Arc::new(Job {
        base: req.clone(),
        url: if meta.redirect_url.is_empty() {
            req.url.clone()
        } else {
            meta.redirect_url.clone()
        },
        redirect_no_referer: meta.redirect_no_referer,
        path: target.to_path_buf(),
        total: AtomicI64::new(size),
        start_offset,
        progress,
        cancelled,
        user_agent: config.user_agent.clone(),
        // 校验器来自 Resolve（强 ETag 优先，其次 Date+Last-Modified）：
        // 既给 Range 请求钉 If-Range，也写进 `.gopeed` 快照供跨进程续传核对。
        if_range: match &resume {
            Some(snapshot) => snapshot.validator.clone(),
            None => meta.if_range.clone(),
        },
        stop: AtomicBool::new(false),
        range_mode: AtomicBool::new(true),
        sequential: AtomicBool::new(false),
        error: Mutex::new(None),
        conns: Mutex::new(Vec::new()),
        remaining: AtomicUsize::new(0),
        finished: Mutex::new(false),
        finished_cv: Condvar::new(),
        max_retries: config.max_retries as i64,
        prefetch: Mutex::new(prefetch),
        fallback: AtomicBool::new(prefetch_live),
        takeover: AtomicBool::new(false),
    });

    // 上游 Restore：把快照里的剩余区间还原成连接，首批直接启动这些连接，
    // 之后仍按慢启动策略从最大的剩余区间继续切分。
    let mut restored_pending: Vec<Arc<Conn>> = Vec::new();
    if let Some(snapshot) = &resume {
        let mut conns = job.conns.lock().unwrap();
        for (index, span) in snapshot.ranges.iter().enumerate() {
            let conn = Arc::new(Conn {
                id: index,
                chunk: Mutex::new(ChunkState {
                    begin: span.begin,
                    end: Some(span.end),
                    downloaded: 0,
                    pending: 0,
                }),
                done: AtomicBool::new(false),
            });
            job.progress.register_connection(0);
            conns.push(conn.clone());
            restored_pending.push(conn);
        }
    }

    // 定时把最新剩余区间写进 `.gopeed` 快照，供暂停/中断后跨进程续传。
    let saver_stop = Arc::new(AtomicBool::new(false));
    let saver = if size > 0 {
        let save_job = job.clone();
        let save_target = target.to_path_buf();
        let save_stop = saver_stop.clone();
        Some(std::thread::spawn(move || loop {
            if save_stop.load(Ordering::SeqCst) {
                break;
            }
            if let Some(snapshot) = build_snapshot(&save_job) {
                let _ = save_snapshot(&save_target, &snapshot);
            }
            std::thread::sleep(Duration::from_millis(400));
        }))
    } else {
        None
    };

    let slow = SlowStartController::new(connections);
    let (tx, rx) = mpsc::channel();
    let mut handles = Vec::new();
    let mut gates: Vec<Arc<(Mutex<bool>, Condvar)>> = Vec::new();

    loop {
        if job.stopped() || job.has_error() {
            break;
        }
        let batch = slow.get_next_batch_size();
        if batch == 0 {
            break;
        }
        let new_conns = if restored_pending.is_empty() {
            allocate_connections(&job, batch)
        } else {
            std::mem::take(&mut restored_pending)
        };
        if new_conns.is_empty() {
            // 没有可分片的工作，进入稳态。
            break;
        }
        slow.commit_batch(new_conns.len());
        job.remaining.fetch_add(new_conns.len(), Ordering::SeqCst);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        for conn in new_conns.iter().cloned() {
            let worker_job = job.clone();
            let worker_tx = tx.clone();
            let worker_gate = gate.clone();
            handles.push(std::thread::spawn(move || {
                run_worker(worker_job, conn, worker_tx, worker_gate)
            }));
        }
        // 本批全部拿到首个响应（或首请求失败）后再决定是否继续扩张。
        for _ in 0..new_conns.len() {
            let _ = rx.recv_timeout(BATCH_READY_TIMEOUT);
        }
        gates.push(gate);
        if job.sequential.load(Ordering::SeqCst) || job.all_done() {
            break;
        }
        // 本批切分已经发生在上一轮 allocate 里；现在放开更早批次的读闸门，
        // 让新一批连接与旧连接并行下载。当前批留到下一轮再放。
        for gate in gates.iter().rev().skip(1) {
            open_gate(gate);
        }
    }

    for gate in &gates {
        open_gate(gate);
    }
    drop(tx);
    for handle in handles {
        let _ = handle.join();
    }
    saver_stop.store(true, Ordering::SeqCst);
    if let Some(saver) = saver {
        let _ = saver.join();
    }

    if let Some(message) = job.take_error() {
        save_partial_snapshot(&job, target);
        return Err(StartError::retryable(message));
    }
    if job.cancelled.load(Ordering::SeqCst) {
        save_partial_snapshot(&job, target);
        return Err(StartError::cancelled());
    }

    let downloaded = job.progress.downloaded();
    let total = job.size();
    if total > 0 && downloaded < total {
        save_partial_snapshot(&job, target);
        return Err(StartError::retryable(format!(
            "{ERR_INCOMPLETE_RESPONSE}: downloaded {downloaded} of {total}"
        )));
    }
    let final_size = if total > 0 { total } else { downloaded };
    job.progress.total.store(final_size, Ordering::SeqCst);
    // 上游在 downloadLoop 收尾时校验整份文件；失败即 stateError 且不自动重试。
    if let Err(error) = verify_checksum(target, options.checksum.as_ref()) {
        remove_snapshot(target);
        return Err(StartError::checksum(error));
    }
    remove_snapshot(target);
    job.progress.finish();
    Ok(StartOutcome {
        downloaded,
        size: final_size,
        attempts: 1,
        connections: job.conn_count(),
    })
}

/// 由当前各连接的已写进度推导剩余区间，对应上游 `Store` 里的
/// `snapshotConnectionsLocked`：`downloaded` 在 `write_at` 之后才自增，
/// 所以 `begin + downloaded` 精确指向下一个未写字节。
fn build_snapshot(job: &Job) -> Option<ResumeSnapshot> {
    let size = job.size();
    if size <= 0
        || job.if_range.is_empty()
        || job.fallback_active()
        || job.takeover.load(Ordering::SeqCst)
        || job.sequential.load(Ordering::SeqCst)
        || !job.range_mode.load(Ordering::SeqCst)
    {
        return None;
    }
    let conns = job.conns.lock().unwrap();
    // 连接尚未建立时不能写出空 ranges 的“已完成”快照，否则会被误判为全量下载完成。
    if conns.is_empty() {
        return None;
    }
    let mut ranges = Vec::new();
    for conn in conns.iter() {
        let chunk = conn.snapshot();
        let start = chunk.begin + chunk.downloaded;
        let end = chunk.end?;
        if start <= end {
            ranges.push(RangeSpan { begin: start, end });
        }
    }
    ranges.sort_by_key(|span| span.begin);
    Some(ResumeSnapshot {
        version: SNAPSHOT_VERSION,
        redirect_url: job.url.clone(),
        redirect_no_referer: job.redirect_no_referer,
        size,
        validator: job.if_range.clone(),
        ranges,
    })
}

/// 失败/暂停/取消收尾时保存最后一次剩余区间；已降级为顺序流则不留快照。
fn save_partial_snapshot(job: &Job, target: &Path) {
    if let Some(snapshot) = build_snapshot(job) {
        let _ = save_snapshot(target, &snapshot);
    } else {
        remove_snapshot(target);
    }
}

/// 上游 `expandConnections`：首批开一条主连接，后续每批从剩余工作量最大的
/// 连接右半段切出，切不动就停在当前连接数。
fn allocate_connections(job: &Job, batch: usize) -> Vec<Arc<Conn>> {
    let mut conns = job.conns.lock().unwrap();
    let mut created = Vec::new();

    if conns.is_empty() {
        let total = job.size();
        let begin = job.start_offset;
        let chunk = if total > 0 {
            ChunkState {
                begin,
                end: Some(total - 1),
                downloaded: 0,
                pending: 0,
            }
        } else {
            ChunkState {
                begin,
                end: None,
                downloaded: 0,
                pending: 0,
            }
        };
        let conn = Arc::new(Conn {
            id: 0,
            chunk: Mutex::new(chunk),
            done: AtomicBool::new(false),
        });
        job.progress.register_connection(begin);
        conns.push(conn.clone());
        created.push(conn);
        return created;
    }

    for _ in 0..batch {
        let mut best: Option<(usize, i64)> = None;
        for (index, conn) in conns.iter().enumerate() {
            if conn.done.load(Ordering::SeqCst) {
                continue;
            }
            let chunk = conn.snapshot();
            let Some(_) = chunk.end else {
                // 开放式区间先由首连接探明总长度再参与切分。
                continue;
            };
            let remain = chunk.remain();
            if remain > STEAL_MIN_CHUNK_SIZE * 2
                && best
                    .map(|(_, best_remain)| remain > best_remain)
                    .unwrap_or(true)
            {
                best = Some((index, remain));
            }
        }
        let Some((index, remain)) = best else {
            break;
        };
        let victim = conns[index].clone();
        let (split_point, end) = {
            let mut chunk = victim.chunk.lock().unwrap();
            let end = chunk.end.expect("bounded chunk must have end");
            let split = end - remain / 2;
            chunk.end = Some(split);
            (split, end)
        };
        let id = conns.len();
        let conn = Arc::new(Conn {
            id,
            chunk: Mutex::new(ChunkState {
                begin: split_point + 1,
                end: Some(end),
                downloaded: 0,
                pending: 0,
            }),
            done: AtomicBool::new(false),
        });
        job.progress.register_connection(0);
        conns.push(conn.clone());
        created.push(conn);
    }
    created
}

/// 上游 `helpOtherConnection`：自己分片下完后从别人剩余工作里再切一半。
fn try_steal(job: &Job, self_conn: &Arc<Conn>) -> bool {
    let conns = job.conns.lock().unwrap();
    let mut best: Option<(usize, i64)> = None;
    for (index, conn) in conns.iter().enumerate() {
        if Arc::ptr_eq(conn, self_conn) || conn.done.load(Ordering::SeqCst) {
            continue;
        }
        let chunk = conn.snapshot();
        let Some(_) = chunk.end else { continue };
        let remain = chunk.remain();
        if remain > STEAL_MIN_CHUNK_SIZE * 2
            && best
                .map(|(_, best_remain)| remain > best_remain)
                .unwrap_or(true)
        {
            best = Some((index, remain));
        }
    }
    let Some((index, remain)) = best else {
        return false;
    };
    let victim = conns[index].clone();
    let (split_point, end) = {
        let mut chunk = victim.chunk.lock().unwrap();
        let end = chunk.end.expect("bounded chunk must have end");
        let split = end - remain / 2;
        chunk.end = Some(split);
        (split, end)
    };
    let mut own = self_conn.chunk.lock().unwrap();
    *own = ChunkState {
        begin: split_point + 1,
        end: Some(end),
        downloaded: 0,
        pending: 0,
    };
    true
}

fn run_worker(
    job: Arc<Job>,
    conn: Arc<Conn>,
    ready: Sender<usize>,
    gate: Arc<(Mutex<bool>, Condvar)>,
) {
    let mut signal = ReadySignal {
        tx: Some(ready),
        id: conn.id,
    };

    let client = match build_client(&job.base) {
        Ok(client) => client,
        Err(error) => {
            job.fail(error.message);
            conn.done.store(true, Ordering::SeqCst);
            job.conn_finished();
            return;
        }
    };
    let mut file = match OpenOptions::new().write(true).open(&job.path) {
        Ok(file) => file,
        Err(error) => {
            job.fail(format!("open target file: {error}"));
            conn.done.store(true, Ordering::SeqCst);
            job.conn_finished();
            return;
        }
    };

    let max_retries = if job.max_retries < 0 {
        u32::MAX
    } else {
        job.max_retries as u32
    };
    let mut retries = 0u32;
    let mut buffer = vec![0u8; CONN_READ_BUFFER_SIZE];

    loop {
        if job.stopped() {
            break;
        }
        // 上游 downloadChunkOnce 前置检查：Resolve 已完整读完时直接用原始
        // 整份响应收尾，不再发无意义的 Range 请求。
        if conn.id == 0 && job.fallback_active() && job.prefetch_done() {
            match job.complete_from_resolve_fallback(&conn) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => {
                    job.fail(error.message);
                    break;
                }
            }
        }
        let chunk = conn.snapshot();
        let mut position = chunk.begin + chunk.downloaded;
        if let Some(end) = chunk.end {
            if position > end {
                // 本片已经下完：先尝试帮别人分担，否则退出。
                if try_steal(&job, &conn) {
                    retries = 0;
                    continue;
                }
                break;
            }
        }
        // 上游 `rangeStart = max(rangeStart, prefetchSize)`：接管前预取仍在
        // 推进，首个 Range 请求从预取当前位置开始，避免重复下载前缀。
        if conn.id == 0 && job.fallback_active() {
            let prefetch_now = job.prefetch_size();
            if prefetch_now > position {
                position = prefetch_now;
            }
        }

        let requested_end = conn.snapshot().end;
        let request = build_range_request(&job, position, requested_end);
        let response = match send_once(&client, &request, &job.user_agent) {
            Ok((_, response)) => response,
            Err(error) => {
                signal.fire();
                wait_gate(&gate);
                if conn.id == 0 && job.fallback_active() && job.prefetch_done() {
                    match job.complete_from_resolve_fallback(&conn) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(fallback_error) => {
                            job.fail(fallback_error.message);
                            break;
                        }
                    }
                }
                retries += 1;
                job.progress.record_retry(conn.id);
                if retries > max_retries {
                    job.fail(error.message);
                    break;
                }
                if !wait_backoff(retries, &job) {
                    break;
                }
                continue;
            }
        };
        let status = response.status().as_u16();
        if status == 206 {
            let content_range = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let content_length = response.content_length().map(|value| value as i64);
            match validate_range_response(
                &content_range,
                content_length,
                position,
                requested_end,
                job.size(),
            ) {
                Ok((_length, total)) => {
                    if requested_end.is_none() {
                        // 开放式 Range 揭示总长度：补 end，并把总大小告诉所有人。
                        job.confirm_size(total);
                        conn.chunk.lock().unwrap().end = Some(total - 1);
                    }
                    // 首个 Range 响应已校验通过：此时才停止 Resolve 预取并复制
                    // 前缀；预取在请求期间继续读，超出 requested_start 的部分
                    // 需要从 Range 响应体开头丢弃。
                    let mut discard = match job.commit_resolve_takeover(&conn, position) {
                        Ok(discard) => discard,
                        Err(error) => {
                            job.fail(error.message);
                            break;
                        }
                    };
                    // 上游 primaryReady 在开放式区间解析之后才发信号：协调线程
                    // 必须等到分片拿到 end 才可能切分。
                    signal.fire();
                    wait_gate(&gate);
                    retries = 0;
                    if let Err(error) =
                        read_chunk_body(&job, &mut file, response, &conn, &mut buffer, &mut discard)
                    {
                        if error.cancelled {
                            break;
                        }
                        retries += 1;
                        job.progress.record_retry(conn.id);
                        if retries > max_retries {
                            job.fail(error.message);
                            break;
                        }
                        if !wait_backoff(retries, &job) {
                            break;
                        }
                    }
                }
                Err(message) => {
                    signal.fire();
                    wait_gate(&gate);
                    retries += 1;
                    job.progress.record_retry(conn.id);
                    if retries > max_retries {
                        job.fail(message);
                        break;
                    }
                    if !wait_backoff(retries, &job) {
                        break;
                    }
                }
            }
            continue;
        }

        if status == 416 && conn.id == 0 {
            signal.fire();
            wait_gate(&gate);
            if job.fallback_active() && job.prefetch_done() {
                match job.complete_from_resolve_fallback(&conn) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(error) => {
                        job.fail(error.message);
                        break;
                    }
                }
            }
        }
        if status == 416 && conn.id == 0 && job.size() == 0 && job.start_offset > 0 {
            // 响应未给 Content-Length（chunked 200）时，Resolve 预取可能在 Start
            // 拿到锁之前就完整读完整个响应体；此时从预取末尾发起开放式 Range
            // 会得到 416。上游在首个 Range 失败后回退到 Resolve 预取体并以此
            // 长度收尾（completeFromResolveFallback），这里对 416 做等价处理：
            // 若响应的 Content-Range 给出总长度，必须与本地预取前缀一致。
            let total_hint = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().strip_prefix("bytes */"))
                .and_then(|value| value.trim().parse::<i64>().ok());
            if total_hint
                .map(|total| total == job.start_offset)
                .unwrap_or(true)
            {
                signal.fire();
                wait_gate(&gate);
                job.confirm_size(job.start_offset);
                conn.chunk.lock().unwrap().end = Some(job.start_offset - 1);
                break;
            }
        }

        if status == 200 {
            signal.fire();
            wait_gate(&gate);
            // 服务器忽略了 Range：只有「唯一的主连接」允许降级为整份顺序流。
            if conn.id == 0 && job.conn_count() == 1 && job.range_mode.load(Ordering::SeqCst) {
                // 上游 resolveFallback CAS：200 是完整表示，先停掉 Resolve
                // 预取并复制前缀（若失败也只是退出 fallback，随后整份 200
                // 会从字节 0 重写覆盖）。
                job.range_mode.store(false, Ordering::SeqCst);
                job.sequential.store(true, Ordering::SeqCst);
                if job.fallback.swap(false, Ordering::SeqCst) {
                    job.takeover.store(true, Ordering::SeqCst);
                    let _ = job.stop_prefetch_and_copy();
                    job.takeover.store(false, Ordering::SeqCst);
                }
                if let Err(error) =
                    read_sequential_fallback(&job, &mut file, response, &conn, &mut buffer)
                {
                    if !error.cancelled {
                        job.fail(error.message);
                    }
                }
                break;
            }
            job.fail(format!(
                "{ERR_RANGE_REQUEST_IGNORED}: expected 206 Partial Content, got 200 OK"
            ));
            break;
        }

        signal.fire();
        wait_gate(&gate);
        retries += 1;
        let message = RequestError::new(status).to_string();
        if retries > max_retries {
            job.fail(message);
            break;
        }
        if !wait_backoff(retries, &job) {
            break;
        }
    }

    conn.done.store(true, Ordering::SeqCst);
    if job.has_error() {
        job.progress.mark_failed(conn.id);
    } else if !job.stopped() {
        job.progress.mark_completed(conn.id);
    }
    job.conn_finished();
}

fn open_gate(gate: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, cv) = &**gate;
    *lock.lock().unwrap() = true;
    cv.notify_all();
}

fn wait_gate(gate: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, cv) = &**gate;
    let mut open = lock.lock().unwrap();
    if *open {
        return;
    }
    let (guard, _) = cv
        .wait_timeout(open, GATE_TIMEOUT)
        .expect("gate mutex poisoned");
    open = guard;
    let _ = *open;
}

fn build_range_request(job: &Job, start: i64, end: Option<i64>) -> Request {
    let mut req = job.base.clone();
    req.url = job.url.clone();
    req.raw_url = job.url.clone();
    if job.redirect_no_referer {
        if let Some(extra) = req.extra.as_mut() {
            extra.header.retain(|key, _| !key.eq_ignore_ascii_case("referer"));
        }
    }
    let extra = req.extra.get_or_insert_with(Default::default);
    extra
        .header
        .insert("Range".to_string(), format_range_header(start, end));
    if !job.if_range.is_empty() {
        extra
            .header
            .insert("If-Range".to_string(), job.if_range.clone());
    }
    req
}

/// 读一段 206 响应体；分片被切走后按最新边界截断，多读的字节丢弃。
fn read_chunk_body(
    job: &Job,
    file: &mut File,
    response: HttpResponse,
    conn: &Arc<Conn>,
    buffer: &mut [u8],
    discard: &mut i64,
) -> Result<(), StartError> {
    let mut reader = TimeoutReader::new(response, READ_TIMEOUT);
    loop {
        if job.stopped() {
            return Err(StartError::cancelled());
        }
        let snapshot = conn.snapshot();
        let remain = snapshot.remain();
        if remain <= 0 && *discard <= 0 {
            return Ok(());
        }
        let want = if *discard > 0 {
            (*discard as usize).min(buffer.len()).max(1)
        } else {
            (remain as usize).min(buffer.len())
        };
        let read = reader
            .read(&mut buffer[..want])
            .map_err(|error| StartError::retryable(error.to_string()))?;
        if read == 0 {
            return Ok(());
        }
        let mut data = &buffer[..read];
        if *discard > 0 {
            let drop_len = (*discard).min(data.len() as i64) as usize;
            *discard -= drop_len as i64;
            data = &data[drop_len..];
        }
        if data.is_empty() {
            continue;
        }
        // 上游 pending：写盘前先把在途字节登记到分片，使并发切分/接管按
        // `remain` 计算时可分配空间时排除这些字节。写入期间分片可能被缩小，
        // 因此落盘长度还要按锁内最新 remain 截断。
        let (position, write_len) = {
            let mut chunk = conn.chunk.lock().unwrap();
            let remain = chunk.remain();
            if remain <= 0 {
                return Ok(());
            }
            let write_len = (data.len() as i64).min(remain) as usize;
            let position = chunk.begin + chunk.downloaded;
            chunk.pending += write_len as i64;
            (position, write_len)
        };
        if let Err(error) = write_at(file, position, &data[..write_len]) {
            conn.chunk.lock().unwrap().pending -= write_len as i64;
            return Err(error);
        }
        {
            let mut chunk = conn.chunk.lock().unwrap();
            chunk.pending -= write_len as i64;
            chunk.downloaded += write_len as i64;
        }
        job.progress.add(write_len as i64);
        job.progress.record_downloaded(conn.id, write_len as i64);
        job.progress.pace(write_len as u64);
    }
}

/// 上游 `fallbackToSequentialDownload` 的消费端：整份 200 响应从字节 0 重写。
fn read_sequential_fallback(
    job: &Job,
    file: &mut File,
    response: HttpResponse,
    conn: &Arc<Conn>,
    buffer: &mut [u8],
) -> Result<(), StartError> {
    let content_length = response.content_length();
    let mut reader = TimeoutReader::new(response, READ_TIMEOUT);
    file.set_len(0)
        .map_err(|error| StartError::retryable(format!("truncate target file: {error}")))?;
    job.progress.downloaded.store(0, Ordering::SeqCst);
    {
        let mut chunk = conn.chunk.lock().unwrap();
        *chunk = ChunkState {
            begin: 0,
            end: content_length.map(|length| length as i64 - 1),
            downloaded: 0,
            pending: 0,
        };
    }
    if let Some(length) = content_length {
        job.confirm_size(length as i64);
    }

    let mut written = 0i64;
    loop {
        if job.stopped() {
            return Err(StartError::cancelled());
        }
        let read = reader
            .read(buffer)
            .map_err(|error| StartError::retryable(error.to_string()))?;
        if read == 0 {
            break;
        }
        write_at(file, written, &buffer[..read])?;
        written += read as i64;
        job.progress.downloaded.store(written, Ordering::SeqCst);
        job.progress.set_downloaded(conn.id, written);
        conn.chunk.lock().unwrap().downloaded = written;
        job.progress.pace(read as u64);
    }
    let total = job.size();
    if total > 0 && written < total {
        return Err(StartError::retryable(format!(
            "{ERR_INCOMPLETE_RESPONSE}: downloaded {written} of {total}"
        )));
    }
    Ok(())
}

fn write_at(file: &mut File, offset: i64, data: &[u8]) -> Result<(), StartError> {
    file.seek(SeekFrom::Start(offset as u64))
        .map_err(|error| StartError::retryable(format!("seek target file: {error}")))?;
    file.write_all(data)
        .map_err(|error| StartError::retryable(format!("write target file: {error}")))
}

/// 线性退避，可被取消；上限 30 秒与上游一致。
fn wait_backoff(attempt: u32, job: &Job) -> bool {
    let delay = Duration::from_secs(attempt.min(30) as u64);
    let step = Duration::from_millis(50);
    let mut slept = Duration::ZERO;
    while slept < delay {
        if job.stopped() {
            return false;
        }
        let now = delay.saturating_sub(slept).min(step);
        std::thread::sleep(now);
        slept += now;
    }
    !job.stopped()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tiny_http::{Header, Response as TinyResponse, Server};

    fn serve_range(body: Vec<u8>) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let range = request
                    .headers()
                    .iter()
                    .find(|header| header.field.equiv("Range"))
                    .map(|header| header.value.to_string());
                let total = body.len() as i64;
                match range.and_then(|value| parse_test_range(&value, total)) {
                    Some((start, end)) => {
                        let slice = body[start as usize..=end as usize].to_vec();
                        let response = TinyResponse::from_data(slice)
                            .with_status_code(206)
                            .with_header(
                                Header::from_bytes(
                                    "Content-Range",
                                    format!("bytes {start}-{end}/{total}"),
                                )
                                .unwrap(),
                            );
                        let _ = request.respond(response);
                    }
                    None => {
                        let _ = request.respond(TinyResponse::from_data(body.clone()));
                    }
                }
                if body.is_empty() {
                    break;
                }
            }
        });
        address
    }

    /// 严格服务器：Range 请求必须带匹配的 If-Range 才回 206，否则回整份 200。
    fn serve_strict_if_range(
        body: Vec<u8>,
        expected: String,
        seen: Arc<Mutex<Vec<String>>>,
    ) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let if_range = request
                    .headers()
                    .iter()
                    .find(|header| header.field.equiv("If-Range"))
                    .map(|header| header.value.to_string())
                    .unwrap_or_default();
                seen.lock().unwrap().push(if_range.clone());
                let total = body.len() as i64;
                let range = request
                    .headers()
                    .iter()
                    .find(|header| header.field.equiv("Range"))
                    .map(|header| header.value.to_string());
                if if_range == expected {
                    if let Some((start, end)) =
                        range.and_then(|value| parse_test_range(&value, total))
                    {
                        let slice = body[start as usize..=end as usize].to_vec();
                        let response = TinyResponse::from_data(slice)
                            .with_status_code(206)
                            .with_header(
                                Header::from_bytes(
                                    "Content-Range",
                                    format!("bytes {start}-{end}/{total}"),
                                )
                                .unwrap(),
                            );
                        let _ = request.respond(response);
                        continue;
                    }
                }
                let _ = request.respond(TinyResponse::from_data(body.clone()));
            }
        });
        address
    }

    /// 忽略 Range、始终返回整份 200 的服务器，用于验证单流降级。
    fn serve_plain(body: Vec<u8>) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let _ = request.respond(TinyResponse::from_data(body.clone()));
            }
        });
        address
    }

    fn parse_test_range(value: &str, total: i64) -> Option<(i64, i64)> {
        let value = value.strip_prefix("bytes=")?;
        let (start, end) = value.split_once('-')?;
        let start: i64 = start.parse().ok()?;
        let end: i64 = if end.is_empty() {
            total - 1
        } else {
            end.parse().ok()?
        };
        if start > end || start < 0 || end >= total {
            return None;
        }
        Some((start, end))
    }

    fn body(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    fn run(url: &str, connections: usize) -> (StartOutcome, Vec<u8>) {
        let req = Request {
            raw_url: url.to_string(),
            url: url.to_string(),
            ..Request::default()
        };
        let config = Config {
            connections: connections as i32,
            ..Config::default()
        };
        let meta = crate::engines::gopeed::resolve::ResolveMeta {
            req: req.clone(),
            resource: crate::engines::gopeed::base::Resource {
                size: 0,
                range: true,
                ..Default::default()
            },
            redirect_url: url.to_string(),
            redirect_no_referer: false,
            status: 200,
            if_range: String::new(),
            last_modified: None,
            size_known: false,
            sequential_size_unknown: false,
            range_pending: true,
            reuse_resolve_body: false,
        };
        let dir = std::env::temp_dir().join(format!(
            "qwget-gopeed-range-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = dir.join("range.bin");
        let progress = Arc::new(Progress::default());
        let outcome = start_ranges(
            &req,
            &meta,
            &config,
            &target,
            progress,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let data = std::fs::read(&target).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (outcome, data)
    }

    #[test]
    fn open_ended_first_request_discovers_total() {
        // 超过 2 × 512KiB 才有资格切分，与上游最小切分块一致。
        let payload = body(3 * 1024 * 1024);
        let url = serve_range(payload.clone());
        let (outcome, data) = run(&url, 4);
        assert_eq!(
            outcome.size,
            payload.len() as i64,
            "开放式首请求必须从 Content-Range 拿到总长"
        );
        assert!(outcome.connections >= 2, "已知总长后必须扩连");
        assert_eq!(data, payload);
    }

    #[test]
    fn multi_connection_download_matches_body() {
        let payload = body(1024 * 1024 + 777);
        let url = serve_range(payload.clone());
        let (outcome, data) = run(&url, 8);
        assert_eq!(outcome.downloaded, payload.len() as i64);
        assert_eq!(data, payload);
        assert!(outcome.connections > 1);
    }

    #[test]
    fn range_ignored_falls_back_to_single_stream() {
        let payload = body(100_000);
        let url = serve_plain(payload.clone());
        let req = Request {
            raw_url: url.clone(),
            url: url.clone(),
            ..Request::default()
        };
        let meta = crate::engines::gopeed::resolve::ResolveMeta {
            req: req.clone(),
            resource: crate::engines::gopeed::base::Resource {
                size: payload.len() as i64,
                range: true,
                ..Default::default()
            },
            redirect_url: url.clone(),
            redirect_no_referer: false,
            status: 200,
            if_range: String::new(),
            last_modified: None,
            size_known: true,
            sequential_size_unknown: false,
            range_pending: false,
            reuse_resolve_body: true,
        };
        let dir = std::env::temp_dir().join(format!(
            "qwget-gopeed-range-200-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = dir.join("plain.bin");
        let progress = Arc::new(Progress::default());
        let outcome = start_ranges(
            &req,
            &meta,
            &Config::default(),
            &target,
            progress,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(outcome.connections, 1, "降级后只能有一条连接");
        assert_eq!(outcome.downloaded, payload.len() as i64);
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_requests_pin_if_range_when_prefix_resumed() {
        let payload = body(2 * 1024 * 1024);
        let total = payload.len() as i64;
        let validator = "\"v1\"".to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let url = serve_strict_if_range(payload.clone(), validator.clone(), seen.clone());
        let req = Request {
            raw_url: url.clone(),
            url: url.clone(),
            ..Request::default()
        };
        let meta = crate::engines::gopeed::resolve::ResolveMeta {
            req: req.clone(),
            resource: crate::engines::gopeed::base::Resource {
                size: total,
                range: true,
                ..Default::default()
            },
            redirect_url: url.clone(),
            redirect_no_referer: false,
            status: 206,
            if_range: validator.clone(),
            last_modified: None,
            size_known: true,
            sequential_size_unknown: false,
            range_pending: false,
            reuse_resolve_body: false,
        };
        let dir = std::env::temp_dir().join(format!(
            "qwget-gopeed-ifrange-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("ifrange.bin");
        let prefix = 256 * 1024usize;
        std::fs::write(&target, &payload[..prefix]).unwrap();
        let config = Config {
            connections: 2,
            ..Config::default()
        };
        let outcome = start_ranges_at(
            &req,
            &meta,
            &config,
            &target,
            Arc::new(Progress::default()),
            Arc::new(AtomicBool::new(false)),
            &StartOptions::default(),
            prefix as i64,
        )
        .unwrap();
        assert_eq!(outcome.downloaded, total);
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty(), "至少发出一次 Range 请求");
        assert!(
            seen.iter().all(|value| value == &validator),
            "所有 Range 请求都要钉住 If-Range，实际: {seen:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allocate_splits_largest_chunk_in_half() {
        let job = Job {
            base: Request::default(),
            url: String::new(),
            redirect_no_referer: false,
            path: PathBuf::new(),
            total: AtomicI64::new(4 * 1024 * 1024),
            start_offset: 0,
            progress: Arc::new(Progress::default()),
            cancelled: Arc::new(AtomicBool::new(false)),
            user_agent: String::new(),
            if_range: String::new(),
            stop: AtomicBool::new(false),
            range_mode: AtomicBool::new(true),
            sequential: AtomicBool::new(false),
            error: Mutex::new(None),
            conns: Mutex::new(Vec::new()),
            remaining: AtomicUsize::new(0),
            finished: Mutex::new(false),
            finished_cv: Condvar::new(),
            max_retries: 5,
            prefetch: Mutex::new(None),
            fallback: AtomicBool::new(false),
            takeover: AtomicBool::new(false),
        };
        let first = allocate_connections(&job, 1);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].snapshot().end, Some(4 * 1024 * 1024 - 1));

        let second = allocate_connections(&job, 2);
        assert_eq!(second.len(), 2, "剩余工作足够时必须切出两条连接");
        let halves: Vec<i64> = second.iter().map(|conn| conn.remain()).collect();
        assert!(halves.iter().all(|remain| *remain > 0));
        // 所有分片拼起来仍覆盖整个文件，且互不重叠。
        let mut ranges: Vec<(i64, i64)> = job
            .conns
            .lock()
            .unwrap()
            .iter()
            .map(|conn| {
                let chunk = conn.snapshot();
                (chunk.begin, chunk.end.unwrap())
            })
            .collect();
        ranges.sort();
        assert_eq!(ranges.first().unwrap().0, 0);
        assert_eq!(ranges.last().unwrap().1, 4 * 1024 * 1024 - 1);
        for window in ranges.windows(2) {
            assert_eq!(window[0].1 + 1, window[1].0, "分片之间不能有缝隙或重叠");
        }
    }

    #[derive(Default)]
    struct ResumeServerLog {
        if_ranges: Vec<String>,
        ranges: Vec<String>,
    }

    struct SlowReader {
        data: Vec<u8>,
        pos: usize,
        chunk: usize,
        delay: Duration,
    }

    impl Read for SlowReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            let want = buf.len().min(self.chunk).min(self.data.len() - self.pos);
            buf[..want].copy_from_slice(&self.data[self.pos..self.pos + want]);
            self.pos += want;
            Ok(want)
        }
    }

    /// 带 ETag 与 Range 的测试服务器：记录 If-Range/Range；每个请求独立线程
    /// 响应，可选慢速吐字节，用来观察暂停与恢复。
    fn serve_resume_test(
        body: Vec<u8>,
        validator: &'static str,
        slow: Option<(usize, Duration)>,
        log: Arc<Mutex<ResumeServerLog>>,
    ) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let log = log.clone();
                let body = body.clone();
                std::thread::spawn(move || {
                    let if_range = request
                        .headers()
                        .iter()
                        .find(|header| header.field.equiv("If-Range"))
                        .map(|header| header.value.to_string())
                        .unwrap_or_default();
                    let range = request
                        .headers()
                        .iter()
                        .find(|header| header.field.equiv("Range"))
                        .map(|header| header.value.to_string());
                    {
                        let mut entry = log.lock().unwrap();
                        entry.if_ranges.push(if_range);
                        entry.ranges.push(range.clone().unwrap_or_default());
                    }
                    let total = body.len() as i64;
                    let (chunk, delay) = slow.unwrap_or((usize::MAX, Duration::ZERO));
                    if let Some((start, end)) =
                        range.and_then(|value| parse_test_range(&value, total))
                    {
                        let slice = body[start as usize..=end as usize].to_vec();
                        let len = slice.len();
                        let headers = vec![
                            Header::from_bytes(
                                "Content-Range",
                                format!("bytes {start}-{end}/{total}").as_bytes(),
                            )
                            .unwrap(),
                            Header::from_bytes("ETag", validator.as_bytes()).unwrap(),
                            Header::from_bytes("Accept-Ranges", &b"bytes"[..]).unwrap(),
                        ];
                        let reader = SlowReader {
                            data: slice,
                            pos: 0,
                            chunk,
                            delay,
                        };
                        let response = TinyResponse::new(
                            tiny_http::StatusCode(206),
                            headers,
                            reader,
                            Some(len),
                            None,
                        );
                        let _ = request.respond(response);
                        return;
                    }
                    let headers = vec![
                        Header::from_bytes("ETag", validator.as_bytes()).unwrap(),
                        Header::from_bytes("Accept-Ranges", &b"bytes"[..]).unwrap(),
                    ];
                    let len = body.len();
                    let reader = SlowReader {
                        data: body,
                        pos: 0,
                        chunk,
                        delay,
                    };
                    let response = TinyResponse::new(
                        tiny_http::StatusCode(200),
                        headers,
                        reader,
                        Some(len),
                        None,
                    );
                    let _ = request.respond(response);
                });
            }
        });
        address
    }

    fn resume_meta(
        url: &str,
        total: i64,
        validator: &str,
    ) -> crate::engines::gopeed::resolve::ResolveMeta {
        let req = Request {
            raw_url: url.to_string(),
            url: url.to_string(),
            ..Request::default()
        };
        crate::engines::gopeed::resolve::ResolveMeta {
            req,
            resource: crate::engines::gopeed::base::Resource {
                size: total,
                range: true,
                ..Default::default()
            },
            redirect_url: url.to_string(),
            redirect_no_referer: false,
            status: 206,
            if_range: validator.to_string(),
            last_modified: None,
            size_known: true,
            sequential_size_unknown: false,
            range_pending: false,
            reuse_resolve_body: false,
        }
    }

    fn resume_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qwget-gopeed-resume-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resume_snapshot_continues_remaining_ranges_with_if_range() {
        let payload = body(2 * 1024 * 1024 + 333);
        let total = payload.len() as i64;
        let validator = "\"v1\"";
        let log = Arc::new(Mutex::new(ResumeServerLog::default()));
        let url = serve_resume_test(payload.clone(), validator, None, log.clone());
        let meta = resume_meta(&url, total, validator);
        let dir = resume_dir("remaining");
        let target = dir.join("resume.bin");
        let prefix = 300 * 1024i64;
        std::fs::write(&target, &payload[..prefix as usize]).unwrap();
        let mid = prefix + (total - prefix) / 2;
        let snapshot = ResumeSnapshot {
            version: SNAPSHOT_VERSION,
            redirect_url: String::new(),
            redirect_no_referer: false,
            size: total,
            validator: validator.to_string(),
            ranges: vec![
                RangeSpan {
                    begin: prefix,
                    end: mid,
                },
                RangeSpan {
                    begin: mid + 1,
                    end: total - 1,
                },
            ],
        };
        save_snapshot(&target, &snapshot).unwrap();
        let config = Config {
            connections: 2,
            ..Config::default()
        };
        let outcome = start_ranges_resume(
            &meta.req,
            &meta,
            &config,
            &target,
            Arc::new(Progress::default()),
            Arc::new(AtomicBool::new(false)),
            &StartOptions::default(),
            snapshot,
        )
        .unwrap();
        assert_eq!(outcome.downloaded, total);
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        assert!(
            crate::engines::gopeed::resume::read_snapshot(&target).is_none(),
            "完成后应删除快照"
        );
        let log = log.lock().unwrap();
        assert!(!log.ranges.is_empty());
        assert!(
            log.if_ranges.iter().all(|value| value == validator),
            "恢复后的 Range 请求必须钉住校验器: {:?}",
            log.if_ranges
        );
        assert!(
            log.ranges
                .iter()
                .all(|value| !value.starts_with("bytes=0-")),
            "恢复后不应从字节 0 重下: {:?}",
            log.ranges
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_rejected_when_validator_changes() {
        let payload = body(700 * 1024);
        let total = payload.len() as i64;
        let log = Arc::new(Mutex::new(ResumeServerLog::default()));
        let url = serve_resume_test(payload.clone(), "\"v2\"", None, log.clone());
        let meta = resume_meta(&url, total, "\"v2\"");
        let dir = resume_dir("validator");
        let target = dir.join("resume.bin");
        let prefix = 128 * 1024usize;
        std::fs::write(&target, &payload[..prefix]).unwrap();
        let old = ResumeSnapshot {
            version: SNAPSHOT_VERSION,
            redirect_url: String::new(),
            redirect_no_referer: false,
            size: total,
            validator: "\"v1\"".to_string(),
            ranges: vec![RangeSpan {
                begin: prefix as i64,
                end: total - 1,
            }],
        };
        save_snapshot(&target, &old).unwrap();
        let outcome = start_ranges_resume(
            &meta.req,
            &meta,
            &Config {
                connections: 2,
                ..Config::default()
            },
            &target,
            Arc::new(Progress::default()),
            Arc::new(AtomicBool::new(false)),
            &StartOptions::default(),
            old,
        )
        .unwrap();
        assert_eq!(outcome.downloaded, total);
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        assert!(crate::engines::gopeed::resume::read_snapshot(&target).is_none());
        let log = log.lock().unwrap();
        assert!(
            log.ranges.iter().any(|value| value.starts_with("bytes=0-")),
            "校验器变化时必须从头重下: {:?}",
            log.ranges
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn serve_prefetch_takeover(
        body: Vec<u8>,
        first_chunk_delay: Duration,
        range_delay: Duration,
        range_ignored: bool,
        log: Arc<Mutex<ResumeServerLog>>,
    ) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let body = body.clone();
                let log = log.clone();
                std::thread::spawn(move || {
                    let range = request
                        .headers()
                        .iter()
                        .find(|header| header.field.equiv("Range"))
                        .map(|header| header.value.to_string());
                    if let Some(range) = range {
                        log.lock().unwrap().ranges.push(range.clone());
                        if !range_delay.is_zero() {
                            std::thread::sleep(range_delay);
                        }
                        let total = body.len() as i64;
                        if range_ignored {
                            let _ = request.respond(TinyResponse::from_data(body));
                            return;
                        }
                        let Some((start, end)) = parse_test_range(&range, total) else {
                            let _ = request.respond(TinyResponse::from_data(body));
                            return;
                        };
                        let slice = body[start as usize..=end as usize].to_vec();
                        let response = TinyResponse::from_data(slice)
                            .with_status_code(206)
                            .with_header(
                                Header::from_bytes(
                                    "Content-Range",
                                    format!("bytes {start}-{end}/{total}"),
                                )
                                .unwrap(),
                            )
                            .with_header(Header::from_bytes("ETag", "\"prefetch-v1\"").unwrap());
                        let _ = request.respond(response);
                        return;
                    }
                    let len = body.len();
                    let headers = vec![
                        Header::from_bytes("Accept-Ranges", &b"bytes"[..]).unwrap(),
                        Header::from_bytes("ETag", &b"\"prefetch-v1\""[..]).unwrap(),
                        Header::from_bytes("Content-Length", len.to_string().as_bytes()).unwrap(),
                    ];
                    let reader = SlowReader {
                        data: body,
                        pos: 0,
                        chunk: 4 * 1024,
                        delay: first_chunk_delay,
                    };
                    let response = TinyResponse::new(
                        tiny_http::StatusCode(200),
                        headers,
                        reader,
                        Some(len),
                        None,
                    );
                    let _ = request.respond(response);
                });
            }
        });
        address
    }

    #[test]
    fn live_resolve_prefetch_overlap_is_discarded_after_takeover() {
        let payload = body(384 * 1024 + 123);
        let total = payload.len() as i64;
        let log = Arc::new(Mutex::new(ResumeServerLog::default()));
        let url = serve_prefetch_takeover(
            payload.clone(),
            Duration::from_millis(15),
            Duration::from_millis(80),
            false,
            log.clone(),
        );
        let req = Request {
            raw_url: url.clone(),
            url: url.clone(),
            ..Request::default()
        };
        let mut outcome = crate::engines::gopeed::resolve::resolve(
            &req,
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(outcome.meta.resource.range);
        // 测试服务器用 chunked 200；补成已知总长的常见场景以覆盖
        // requested_end = Some(total - 1) 的 Range 校验路径。
        outcome.meta.resource.size = total;
        outcome.meta.size_known = true;
        let prefetch = outcome.prefetch.as_ref().expect("Range 资源应启动预取");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while prefetch.prefetched() < 8 * 1024 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prefetch.prefetched() >= 8 * 1024, "预取应先读到一段前缀");
        let dir = resume_dir("prefetch-overlap");
        let target = dir.join("overlap.bin");
        let progress = Arc::new(Progress::default());
        let start = crate::engines::gopeed::start::start_with_options(
            outcome,
            &Config {
                connections: 1,
                ..Config::default()
            },
            &target,
            progress,
            Arc::new(AtomicBool::new(false)),
            &StartOptions::default(),
        )
        .unwrap();
        assert_eq!(start.downloaded, total);
        assert_eq!(start.size, total);
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        let log = log.lock().unwrap();
        assert!(!log.ranges.is_empty(), "接管后应发起 Range 请求");
        assert!(
            !log.ranges[0].starts_with("bytes=0-"),
            "首个 Range 应从预取当前位置开始: {:?}",
            log.ranges
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_200_stops_prefetch_before_sequential_fallback() {
        let payload = body(192 * 1024 + 77);
        let total = payload.len() as i64;
        let log = Arc::new(Mutex::new(ResumeServerLog::default()));
        let url = serve_prefetch_takeover(
            payload.clone(),
            Duration::from_millis(15),
            Duration::from_millis(20),
            true,
            log.clone(),
        );
        let req = Request {
            raw_url: url.clone(),
            url: url.clone(),
            ..Request::default()
        };
        let outcome = crate::engines::gopeed::resolve::resolve(
            &req,
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let prefetch = outcome.prefetch.as_ref().expect("Range 资源应启动预取");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while prefetch.prefetched() < 4 * 1024 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prefetch.prefetched() > 0);
        let dir = resume_dir("prefetch-200");
        let target = dir.join("fallback.bin");
        let start = crate::engines::gopeed::start::start_with_options(
            outcome,
            &Config {
                connections: 2,
                ..Config::default()
            },
            &target,
            Arc::new(Progress::default()),
            Arc::new(AtomicBool::new(false)),
            &StartOptions::default(),
        )
        .unwrap();
        assert_eq!(start.downloaded, total);
        assert_eq!(start.connections, 1, "200 响应只能保留一条顺序连接");
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        assert!(!log.lock().unwrap().ranges.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefetch_completed_before_start_finishes_without_range_request() {
        let payload = body(96 * 1024 + 11);
        let total = payload.len() as i64;
        let log = Arc::new(Mutex::new(ResumeServerLog::default()));
        let url = serve_prefetch_takeover(
            payload.clone(),
            Duration::ZERO,
            Duration::from_millis(20),
            false,
            log.clone(),
        );
        let req = Request {
            raw_url: url.clone(),
            url: url.clone(),
            ..Request::default()
        };
        let outcome = crate::engines::gopeed::resolve::resolve(
            &req,
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let prefetch = outcome.prefetch.as_ref().expect("Range 资源应启动预取");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !prefetch.is_done() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prefetch.is_done(), "快速响应应在 Start 前完成预取");
        assert_eq!(prefetch.prefetched(), total);
        let dir = resume_dir("prefetch-complete");
        let target = dir.join("complete.bin");
        let start = crate::engines::gopeed::start::start_with_options(
            outcome,
            &Config::default(),
            &target,
            Arc::new(Progress::default()),
            Arc::new(AtomicBool::new(false)),
            &StartOptions::default(),
        )
        .unwrap();
        // chunked 200 在 Resolve 时不知道总长；上游仍创建首个连接，
        // 在 downloadChunkOnce 前用完整 Resolve 响应收尾，不再发 Range 请求。
        assert_eq!(start.connections, 1);
        assert_eq!(start.downloaded, total);
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        assert!(log.lock().unwrap().ranges.is_empty(), "不应再发 Range 请求");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pause_saves_snapshot_and_resume_finishes() {
        let payload = body(1024 * 1024);
        let total = payload.len() as i64;
        let validator = "\"v1\"";
        let log = Arc::new(Mutex::new(ResumeServerLog::default()));
        let url = serve_resume_test(
            payload.clone(),
            validator,
            Some((16 * 1024, Duration::from_millis(20))),
            log.clone(),
        );
        let meta = resume_meta(&url, total, validator);
        let config = Config {
            connections: 1,
            ..Config::default()
        };
        let dir = resume_dir("pause");
        let target = dir.join("resume.bin");
        let progress = Arc::new(Progress::default());
        let cancelled = Arc::new(AtomicBool::new(false));
        let handle = {
            let req = meta.req.clone();
            let meta = meta.clone();
            let config = config.clone();
            let target = target.clone();
            let progress = progress.clone();
            let cancelled = cancelled.clone();
            std::thread::spawn(move || {
                start_ranges_with_options(
                    &req,
                    &meta,
                    &config,
                    &target,
                    progress,
                    cancelled,
                    &StartOptions::default(),
                )
            })
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while progress.downloaded() < 100_000 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            progress.downloaded() >= 100_000,
            "下载进度没有推进: {}",
            progress.downloaded()
        );
        cancelled.store(true, Ordering::SeqCst);
        let result = handle.join().unwrap();
        let error = result.expect_err("暂停应返回 cancelled 错误");
        assert!(error.cancelled, "错误应为 cancelled: {}", error.message);
        let snapshot = crate::engines::gopeed::resume::read_snapshot(&target)
            .expect("暂停后应写出 .gopeed 续传快照");
        assert_eq!(snapshot.size, total);
        assert_eq!(snapshot.validator, validator);
        assert!(
            snapshot.downloaded() > 0 && snapshot.downloaded() < total,
            "快照进度应处于中间态: {}",
            snapshot.downloaded()
        );

        let requests_before = log.lock().unwrap().ranges.len();
        let outcome = start_ranges_resume(
            &meta.req,
            &meta,
            &config,
            &target,
            Arc::new(Progress::default()),
            Arc::new(AtomicBool::new(false)),
            &StartOptions::default(),
            snapshot,
        )
        .unwrap();
        assert_eq!(outcome.downloaded, total);
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        assert!(crate::engines::gopeed::resume::read_snapshot(&target).is_none());
        let log = log.lock().unwrap();
        let resumed = &log.ranges[requests_before..];
        assert!(!resumed.is_empty(), "恢复后应发出 Range 请求");
        assert!(
            resumed
                .iter()
                .all(|value| value.starts_with("bytes=") && !value.starts_with("bytes=0-")),
            "恢复后不应从字节 0 重下: {resumed:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
