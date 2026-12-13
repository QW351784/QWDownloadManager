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

use reqwest::blocking::Response;
use reqwest::header::CONTENT_RANGE;

use crate::engines::gopeed::base::Request;
use crate::engines::gopeed::checksum::verify_checksum;
use crate::engines::gopeed::fetcher::{
    SlowStartController, CONN_READ_BUFFER_SIZE, READ_TIMEOUT, STEAL_MIN_CHUNK_SIZE,
};
use crate::engines::gopeed::helper::validate_range_response;
use crate::engines::gopeed::http::{format_range_header, Config, RequestError};
use crate::engines::gopeed::resolve::{build_client, send_once};
use crate::engines::gopeed::start::{
    Progress, StartError, StartOptions, StartOutcome, ERR_INCOMPLETE_RESPONSE,
};
use crate::engines::gopeed::timeout_reader::TimeoutReader;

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
}

impl ChunkState {
    fn remain(&self) -> i64 {
        match self.end {
            Some(end) => end - self.begin + 1 - self.downloaded,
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
    );
    // 上游 downloadLoop 的 defer：结束时按 UseServerCtime 回写文件时间。
    crate::engines::gopeed::start::apply_server_ctime(config, meta, target);
    result
}

fn start_ranges_inner(
    req: &Request,
    meta: &crate::engines::gopeed::resolve::ResolveMeta,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    options: &StartOptions,
    start_offset: i64,
) -> Result<StartOutcome, StartError> {
    let size = meta.resource.size.max(0);
    let start_offset = start_offset.max(0);
    progress.total.store(size, Ordering::SeqCst);
    progress.downloaded.store(start_offset, Ordering::SeqCst);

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
        .truncate(start_offset == 0)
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
        path: target.to_path_buf(),
        total: AtomicI64::new(size),
        start_offset,
        progress,
        cancelled,
        user_agent: config.user_agent.clone(),
        if_range: if start_offset > 0 {
            meta.if_range.clone()
        } else {
            String::new()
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
    });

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
        let new_conns = allocate_connections(&job, batch);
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

    if let Some(message) = job.take_error() {
        return Err(StartError::retryable(message));
    }
    if job.cancelled.load(Ordering::SeqCst) {
        return Err(StartError::cancelled());
    }

    let downloaded = job.progress.downloaded();
    let total = job.size();
    if total > 0 && downloaded < total {
        return Err(StartError::retryable(format!(
            "{ERR_INCOMPLETE_RESPONSE}: downloaded {downloaded} of {total}"
        )));
    }
    let final_size = if total > 0 { total } else { downloaded };
    job.progress.total.store(final_size, Ordering::SeqCst);
    // 上游在 downloadLoop 收尾时校验整份文件；失败即 stateError 且不自动重试。
    verify_checksum(target, options.checksum.as_ref()).map_err(StartError::checksum)?;
    job.progress.finish();
    Ok(StartOutcome {
        downloaded,
        size: final_size,
        attempts: 1,
        connections: job.conn_count(),
    })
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
            }
        } else {
            ChunkState {
                begin,
                end: None,
                downloaded: 0,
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
        let chunk = conn.snapshot();
        let position = chunk.begin + chunk.downloaded;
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

        let requested_end = conn.snapshot().end;
        let request = build_range_request(&job, position, requested_end);
        let response = match send_once(&client, &request, &job.user_agent) {
            Ok((_, response)) => response,
            Err(error) => {
                signal.fire();
                wait_gate(&gate);
                retries += 1;
                job.progress.record_retry(conn.id);
                if retries > max_retries {
                    job.fail(error);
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
                    // 上游 primaryReady 在开放式区间解析之后才发信号：协调线程
                    // 必须等到分片拿到 end 才可能切分。
                    signal.fire();
                    wait_gate(&gate);
                    retries = 0;
                    if let Err(error) =
                        read_chunk_body(&job, &mut file, response, &conn, &mut buffer)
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

        if status == 200 {
            signal.fire();
            wait_gate(&gate);
            // 服务器忽略了 Range：只有「唯一的主连接」允许降级为整份顺序流。
            if conn.id == 0 && job.conn_count() == 1 && job.range_mode.load(Ordering::SeqCst) {
                job.range_mode.store(false, Ordering::SeqCst);
                job.sequential.store(true, Ordering::SeqCst);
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
    response: Response,
    conn: &Arc<Conn>,
    buffer: &mut [u8],
) -> Result<(), StartError> {
    let mut reader = TimeoutReader::new(response, READ_TIMEOUT);
    loop {
        if job.stopped() {
            return Err(StartError::cancelled());
        }
        let chunk = conn.snapshot();
        let position = chunk.begin + chunk.downloaded;
        let want = match chunk.end {
            Some(end) => {
                let limit = end + 1 - position;
                if limit <= 0 {
                    return Ok(());
                }
                (limit as usize).min(buffer.len())
            }
            None => buffer.len(),
        };
        let read = reader
            .read(&mut buffer[..want])
            .map_err(|error| StartError::retryable(error.to_string()))?;
        if read == 0 {
            return Ok(());
        }
        write_at(file, position, &buffer[..read])?;
        conn.chunk.lock().unwrap().downloaded += read as i64;
        job.progress.add(read as i64);
        job.progress.record_downloaded(conn.id, read as i64);
        job.progress.pace(read as u64);
    }
}

/// 上游 `fallbackToSequentialDownload` 的消费端：整份 200 响应从字节 0 重写。
fn read_sequential_fallback(
    job: &Job,
    file: &mut File,
    response: Response,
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
}
