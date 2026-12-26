//! 逐行移植自 Risuko `crates/risuko-engine/src/engine/ftp/sftp_download.rs`
//! （commit 5e2c66c，MIT）。
//!
//! 阻塞版适配：SSH 连接/认证/channel 由独立线程上的当前线程 tokio 运行时装起，
//! `ChannelStream` 经字节桥接入本地同步 `RawSftpSession`；上游 `FuturesUnordered`
//! 的 64 路预读改为顺序读队列（本地 SFTP 会话串行处理请求），仍保留短读缺口补读、
//! 有序落盘、限速、EMA、`.resume` 续传、取消清理与重试语义。
//! 代理：`all-proxy`/`no-proxy` 已接入，SSH 握手由上游同款 `ProxyConnector::connect_tcp`
//! 经 HTTP CONNECT / SOCKS5 隧道后交给 `russh::client::connect_stream`（与直连共用后续认证/SFTP 逻辑）。

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use russh::client;
use russh::keys::PrivateKey;
use serde_json::{Map, Value};

use super::ftp::{is_pasted_private_key, FtpUri};
use super::ftp_download::{
    claim_output, finalize_download, host_port, option_str, retry_transient,
};
use super::limits::{RateLimiter, SpeedEma, Throttle};
use super::mirror::{CancelToken, Mutex as RisukoMutex};
use super::proxy::ProxyConnector;
use super::resume_meta::{self, ResumeMeta};
use super::sftp_wire::{Limits, OpenFlags, RawSftpSession, SftpError, StatusCode, LIMITS_EXT};
use super::ssh_auth::authenticate;
use super::ssh_known_hosts::TofuHandler;

const BUF_SIZE: usize = 64 * 1024;
const MAX_READ_LEN: usize = 256 * 1024;
const WRITE_BUF_SIZE: usize = 512 * 1024;
const SFTP_READ_AHEAD: usize = 64;
const SFTP_CANCEL_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

struct SftpReadChunk {
    offset: u64,
    requested_len: usize,
    data: Vec<u8>,
}

struct OrderedChunkBuffer {
    next_offset: u64,
    pending: BTreeMap<u64, Vec<u8>>,
}

impl OrderedChunkBuffer {
    fn new(next_offset: u64) -> Self {
        Self {
            next_offset,
            pending: BTreeMap::new(),
        }
    }

    fn push(&mut self, chunk: SftpReadChunk) {
        if !chunk.data.is_empty() {
            self.pending.insert(chunk.offset, chunk.data);
        }
    }

    fn pop_ready(&mut self) -> Option<Vec<u8>> {
        let data = self.pending.remove(&self.next_offset)?;
        self.next_offset += data.len() as u64;
        Some(data)
    }
}

fn next_sftp_read_len(file_size: u64, offset: u64, max_len: usize) -> Option<usize> {
    if file_size > 0 {
        if offset >= file_size {
            None
        } else {
            Some(max_len.min((file_size - offset) as usize))
        }
    } else {
        Some(max_len)
    }
}

fn short_read_gap(chunk: &SftpReadChunk, file_size: u64) -> Option<(u64, usize)> {
    let actual_len = chunk.data.len();
    if actual_len == 0 || actual_len >= chunk.requested_len {
        return None;
    }

    let gap_offset = chunk.offset + actual_len as u64;
    if file_size > 0 && gap_offset >= file_size {
        return None;
    }

    let mut gap_len = chunk.requested_len - actual_len;
    if file_size > 0 {
        gap_len = gap_len.min((file_size - gap_offset) as usize);
    }
    (gap_len > 0).then_some((gap_offset, gap_len))
}

fn read_sftp_range(
    sftp: &RawSftpSession,
    handle: &[u8],
    offset: u64,
    len: usize,
) -> Result<SftpReadChunk, String> {
    let data = match sftp.read(handle, offset, len as u32) {
        Ok(data) => data.data,
        Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => Vec::new(),
        Err(SftpError::Timeout) => return Err("SFTP read error: timed out".to_string()),
        Err(e) => return Err(format!("SFTP read error: {e}")),
    };

    Ok(SftpReadChunk {
        offset,
        requested_len: len,
        data,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_sftp_read_loop<F, W>(
    mut read_range: F,
    local_file: &mut BufWriter<W>,
    file_size: u64,
    resume_offset: u64,
    max_read_len: usize,
    completed: &AtomicU64,
    speed: &AtomicU64,
    cancel_token: &CancelToken,
    throttle: &Throttle,
    _read_timeout: Option<Duration>,
) -> Result<u64, String>
where
    F: FnMut(u64, usize) -> Result<SftpReadChunk, String>,
    W: Write,
{
    let mut bytes_downloaded = resume_offset;
    let mut last_speed_time = Instant::now();
    let mut interval_bytes: u64 = 0;
    let mut ema = SpeedEma::new();
    let mut next_read_offset = resume_offset;
    let mut ordered = OrderedChunkBuffer::new(resume_offset);
    let mut pending: VecDeque<(u64, usize)> = VecDeque::new();
    let mut saw_eof = false;

    while pending.len() < SFTP_READ_AHEAD {
        let Some(len) = next_sftp_read_len(file_size, next_read_offset, max_read_len) else {
            break;
        };
        pending.push_back((next_read_offset, len));
        next_read_offset += len as u64;
    }

    let mut transfer_result: Result<(), String> = Ok(());

    'transfer: while let Some((offset, len)) = pending.pop_front() {
        if cancel_token.is_cancelled() {
            transfer_result = Err("Download cancelled".to_string());
            break;
        }

        let chunk = match read_range(offset, len) {
            Ok(chunk) => chunk,
            Err(e) => {
                transfer_result = Err(e);
                break;
            }
        };

        if chunk.data.is_empty() {
            saw_eof = true;
            break;
        }

        if let Some((gap_offset, gap_len)) = short_read_gap(&chunk, file_size) {
            pending.push_front((gap_offset, gap_len));
        }
        ordered.push(chunk);

        while let Some(data) = ordered.pop_ready() {
            let n = data.len();
            throttle.acquire(n);
            if cancel_token.is_cancelled() {
                transfer_result = Err("Download cancelled".to_string());
                break 'transfer;
            }

            if let Err(e) = local_file.write_all(&data) {
                return Err(format!("Failed to write: {e}"));
            }

            bytes_downloaded += n as u64;
            completed.store(bytes_downloaded, Ordering::Relaxed);
            interval_bytes += n as u64;

            let elapsed = last_speed_time.elapsed();
            if elapsed.as_millis() >= 500 {
                speed.store(
                    ema.update(interval_bytes, elapsed.as_secs_f64()),
                    Ordering::Relaxed,
                );
                interval_bytes = 0;
                last_speed_time = Instant::now();
            }
        }

        while !saw_eof && pending.len() < SFTP_READ_AHEAD {
            let Some(len) = next_sftp_read_len(file_size, next_read_offset, max_read_len) else {
                break;
            };
            pending.push_back((next_read_offset, len));
            next_read_offset += len as u64;
        }
    }

    drop(pending);

    let flush_result = local_file
        .flush()
        .map_err(|e| format!("Failed to flush: {e}"));

    match (transfer_result, flush_result) {
        (Ok(()), Ok(())) => Ok(bytes_downloaded),
        (Ok(()), Err(flush_err)) => Err(flush_err),
        (Err(_), Err(flush_err)) => Err(flush_err),
        (Err(err), Ok(())) => Err(err),
    }
}

fn option_u64(options: &Map<String, Value>, key: &str) -> Option<u64> {
    match options.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn read_timeout_from_options(options: &Map<String, Value>) -> Option<Duration> {
    let secs = option_u64(options, "timeout").unwrap_or(60);
    (secs > 0).then(|| Duration::from_secs(secs))
}

// ---- 同步 SSH 会话桥（与 upload_sftp 同构，避免调用方持有 tokio 运行时） ----

struct BridgeStream {
    write_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    read_rx: mpsc::Receiver<Vec<u8>>,
    read_buf: Vec<u8>,
    read_pos: usize,
}

impl Read for BridgeStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.read_pos >= self.read_buf.len() {
            match self.read_rx.recv() {
                Ok(chunk) if !chunk.is_empty() => {
                    self.read_buf = chunk;
                    self.read_pos = 0;
                }
                Ok(_) => continue,
                Err(_) => return Ok(0),
            }
        }
        let available = &self.read_buf[self.read_pos..];
        let n = available.len().min(out.len());
        out[..n].copy_from_slice(&available[..n]);
        self.read_pos += n;
        Ok(n)
    }
}

impl Write for BridgeStream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        self.write_tx
            .send(data.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "SSH channel closed"))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct BridgeParts {
    write_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    read_rx: mpsc::Receiver<Vec<u8>>,
    stop_tx: tokio::sync::watch::Sender<bool>,
}

struct SshConnectionGuard {
    stop_tx: Option<tokio::sync::watch::Sender<bool>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for SshConnectionGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_ssh_thread(
    host: String,
    port: u16,
    user: String,
    password: Option<String>,
    key: Option<PrivateKey>,
    proxy: Option<ProxyConnector>,
    ready_tx: mpsc::SyncSender<Result<BridgeParts, String>>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("SSH connect failed: runtime init: {e}")));
            return;
        }
    };

    runtime.block_on(async move {
        let config = Arc::new(client::Config {
            window_size: 16 * 1024 * 1024,
            maximum_packet_size: 256 * 1024,
            nodelay: true,
            keepalive_interval: Some(Duration::from_secs(30)),
            ..Default::default()
        });
        let addr = host_port(&host, port);
        let connect_result = if let Some(proxy) = proxy {
            match proxy.connect_tcp(&host, port).await {
                Ok(stream) => {
                    client::connect_stream(config, stream, TofuHandler::new(addr.clone())).await
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("SFTP proxy connect failed: {e}")));
                    return;
                }
            }
        } else {
            client::connect(config, &addr, TofuHandler::new(addr.clone())).await
        };
        let mut session = match connect_result {
            Ok(session) => session,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("SSH connect failed: {e}")));
                return;
            }
        };

        match authenticate(&mut session, &user, key, password.as_deref()).await {
            Ok(true) => {}
            Ok(false) => {
                let _ =
                    ready_tx.send(Err("SSH authentication failed: no valid credentials".into()));
                return;
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        }

        let channel = match session.channel_open_session().await {
            Ok(channel) => channel,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("SSH channel open failed: {e}")));
                return;
            }
        };
        if let Err(e) = channel.request_subsystem(true, "sftp").await {
            let _ = ready_tx.send(Err(format!("SFTP subsystem request failed: {e}")));
            return;
        }

        let stream = channel.into_stream();
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (write_tx, mut write_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let (read_tx, read_rx) = mpsc::channel::<Vec<u8>>();
        let (stop_tx, mut stop_rx_read) = tokio::sync::watch::channel(false);
        let mut stop_rx_write = stop_tx.subscribe();

        if ready_tx
            .send(Ok(BridgeParts {
                write_tx,
                read_rx,
                stop_tx,
            }))
            .is_err()
        {
            return;
        }

        let read_loop = async {
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                tokio::select! {
                    changed = stop_rx_read.changed() => {
                        if changed.is_err() || *stop_rx_read.borrow() {
                            break;
                        }
                    }
                    result = reader.read(&mut buf) => {
                        match result {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if read_tx.send(buf[..n].to_vec()).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        };
        let write_loop = async {
            use tokio::io::AsyncWriteExt;
            loop {
                tokio::select! {
                    changed = stop_rx_write.changed() => {
                        if changed.is_err() || *stop_rx_write.borrow() {
                            break;
                        }
                    }
                    msg = write_rx.recv() => {
                        match msg {
                            Some(data) => {
                                if writer.write_all(&data).await.is_err() {
                                    break;
                                }
                            }
                            None => {
                                let _ = writer.shutdown().await;
                                break;
                            }
                        }
                    }
                }
            }
        };
        tokio::join!(read_loop, write_loop);
        drop(session);
    });
}

fn connect_sftp_session(
    host: &str,
    port: u16,
    user: &str,
    password: Option<&str>,
    key: Option<PrivateKey>,
    proxy: Option<ProxyConnector>,
) -> Result<(SshConnectionGuard, RawSftpSession), String> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let host_owned = host.to_string();
    let user_owned = user.to_string();
    let password_owned = password.map(str::to_string);
    let thread = std::thread::Builder::new()
        .name("risuko-sftp-ssh".into())
        .spawn(move || {
            run_ssh_thread(
                host_owned,
                port,
                user_owned,
                password_owned,
                key,
                proxy,
                ready_tx,
            )
        })
        .map_err(|e| format!("SSH connect failed: thread spawn: {e}"))?;

    let parts = match ready_rx.recv_timeout(CONNECT_TIMEOUT) {
        Ok(Ok(parts)) => parts,
        Ok(Err(e)) => return Err(e),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err("SSH connect failed: timed out".to_string())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err("SSH connect failed: thread terminated".to_string())
        }
    };
    let guard = SshConnectionGuard {
        stop_tx: Some(parts.stop_tx),
        thread: Some(thread),
    };
    let stream = BridgeStream {
        write_tx: parts.write_tx,
        read_rx: parts.read_rx,
        read_buf: Vec::new(),
        read_pos: 0,
    };
    let sftp = RawSftpSession::new(stream);
    Ok((guard, sftp))
}

#[allow(clippy::too_many_arguments)]
pub fn run_sftp_download(
    parsed: &FtpUri,
    dir: &str,
    out: &str,
    options: &Map<String, Value>,
    total: Arc<AtomicU64>,
    completed: Arc<AtomicU64>,
    speed: Arc<AtomicU64>,
    connections: Arc<AtomicU32>,
    cancel_token: CancelToken,
    global_limiter: Arc<RateLimiter>,
    task_limiter: Arc<RateLimiter>,
    adopted_filename: Arc<RisukoMutex<Option<String>>>,
) -> Result<PathBuf, String> {
    eprintln!(
        "Starting SFTP download: host={}, path={}",
        parsed.host, parsed.path,
    );

    let dir_path = Path::new(dir);
    fs::create_dir_all(dir_path).map_err(|e| format!("Failed to create dir: {e}"))?;

    let output = claim_output(
        dir_path,
        &parsed.path,
        out,
        options,
        &cancel_token,
        &adopted_filename,
    )?;

    let saved = super::saved_login::for_download(options, parsed)?;
    let (user, password, private_key_source, key_passphrase) = match saved {
        Some(login) => (login.user, login.password, login.private_key, None),
        None => (
            parsed
                .user
                .clone()
                .or_else(|| option_str(options, "sftp-user"))
                .or_else(|| option_str(options, "ftp-user"))
                .unwrap_or_else(|| "root".to_string()),
            parsed
                .password
                .clone()
                .or_else(|| option_str(options, "sftp-passwd"))
                .or_else(|| option_str(options, "ftp-passwd")),
            option_str(options, "sftp-private-key"),
            option_str(options, "sftp-private-key-passphrase"),
        ),
    };

    let proxy = super::util::http_proxy_from_options(options)?;

    let throttle = Throttle::new(global_limiter, task_limiter);
    let job = SftpJob {
        parsed,
        options,
        part_path: &output.part_path,
        user: &user,
        password: password.as_deref(),
        private_key_source: private_key_source.as_deref(),
        key_passphrase: key_passphrase.as_deref(),
        proxy,
        total: &total,
        completed: &completed,
        speed: &speed,
        connections: &connections,
        cancel_token: &cancel_token,
        throttle: &throttle,
        read_timeout: read_timeout_from_options(options),
    };
    retry_transient(options, &cancel_token, || sftp_attempt(&job))?;

    super::http::verify_checksum_option(&output.part_path, options)?;
    if cancel_token.is_cancelled() {
        return Err("Download cancelled".to_string());
    }

    let final_path = finalize_download(
        &output.part_path,
        &output.filename,
        dir_path,
        output.auto_rename,
    )?;
    resume_meta::delete(&output.part_path);
    eprintln!("SFTP download complete: {}", final_path.display());
    Ok(final_path)
}

struct SftpJob<'a> {
    parsed: &'a FtpUri,
    options: &'a Map<String, Value>,
    part_path: &'a Path,
    user: &'a str,
    password: Option<&'a str>,
    private_key_source: Option<&'a str>,
    key_passphrase: Option<&'a str>,
    proxy: Option<ProxyConnector>,
    total: &'a Arc<AtomicU64>,
    completed: &'a Arc<AtomicU64>,
    speed: &'a Arc<AtomicU64>,
    connections: &'a Arc<AtomicU32>,
    cancel_token: &'a CancelToken,
    throttle: &'a Throttle,
    read_timeout: Option<Duration>,
}

fn sftp_attempt(job: &SftpJob<'_>) -> Result<(), String> {
    let parsed = job.parsed;
    let options = job.options;
    let part_path = job.part_path;
    let total = job.total;
    let completed = job.completed;
    let speed = job.speed;
    let connections = job.connections;
    let cancel_token = job.cancel_token;
    let throttle = job.throttle;
    let read_timeout = job.read_timeout;
    let user = job.user;
    let password = job.password;
    let private_key_source = job.private_key_source;
    let key_passphrase = job.key_passphrase;

    let key = match private_key_source.filter(|source| !source.is_empty()) {
        Some(source) => match load_private_key(source, key_passphrase) {
            Ok(key) => Some(key),
            Err(e) => {
                eprintln!("Failed to load SSH key: {e}");
                None
            }
        },
        None => None,
    };

    let (_ssh, sftp) = connect_sftp_session(
        &parsed.host,
        parsed.port,
        user,
        password,
        key,
        job.proxy.clone(),
    )
    .map_err(|e| {
        if e.starts_with("SSH connect failed")
            || e.starts_with("SSH authentication failed")
            || e.starts_with("SFTP proxy connect failed")
        {
            e
        } else {
            format!("SSH connect failed: {e}")
        }
    })?;
    match read_timeout {
        Some(timeout) => sftp.set_timeout(timeout.as_secs().max(1)),
        None => sftp.set_timeout(0),
    }
    let version = sftp
        .init()
        .map_err(|e| format!("SFTP session init failed: {e}"))?;
    let mut max_read_len = BUF_SIZE;
    if version.extensions.get(LIMITS_EXT).is_some_and(|v| v == "1") {
        match sftp.limits() {
            Ok(limits) => {
                if limits.max_read_len > 0 {
                    max_read_len = (limits.max_read_len as usize).min(MAX_READ_LEN);
                }
                sftp.set_limits(Limits::from(limits));
            }
            Err(e) => eprintln!("SFTP limits extension failed: {e}"),
        }
    }

    connections.store(1, Ordering::Relaxed);

    let remote_path = &parsed.path;
    let (file_size, mtime) = match sftp.stat(remote_path) {
        Ok(attrs) => (
            attrs.attrs.size.unwrap_or(0),
            attrs.attrs.mtime.map(i64::from),
        ),
        Err(e) => {
            eprintln!("SFTP stat failed (continuing without size): {e}");
            (0, None)
        }
    };
    if file_size > 0 {
        total.store(file_size, Ordering::Relaxed);
    }
    let current = ResumeMeta {
        size: (file_size > 0).then_some(file_size),
        mtime,
        ..Default::default()
    };

    let existing_size = if part_path.exists() {
        fs::metadata(part_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };

    let stale = resume_meta::should_restart(part_path, existing_size, &current);
    if stale {
        eprintln!("SFTP remote file changed since the partial was started; restarting from 0");
    }

    let resume_offset =
        if !stale && existing_size > 0 && file_size > 0 && existing_size <= file_size {
            existing_size
        } else {
            0
        };

    if resume_offset > 0 {
        completed.store(resume_offset, Ordering::Relaxed);
        eprintln!("Resuming SFTP download from byte {resume_offset}");
    }

    let handle: Arc<[u8]> = sftp
        .open(remote_path, OpenFlags::READ)
        .map_err(|e| format!("SFTP open failed: {e}"))?
        .handle
        .into();

    let raw_file = if resume_offset > 0 {
        fs::OpenOptions::new()
            .write(true)
            .append(true)
            .open(part_path)
            .map_err(|e| format!("Failed to open part file: {e}"))?
    } else {
        fs::File::create(part_path).map_err(|e| format!("Failed to create part file: {e}"))?
    };
    let mut local_file = BufWriter::with_capacity(WRITE_BUF_SIZE, raw_file);
    if resume_offset == 0 {
        resume_meta::save(part_path, &current);
    }

    let transfer_result = run_sftp_read_loop(
        |offset, len| read_sftp_range(&sftp, &handle, offset, len),
        &mut local_file,
        file_size,
        resume_offset,
        max_read_len,
        completed.as_ref(),
        speed.as_ref(),
        cancel_token,
        throttle,
        read_timeout,
    );
    drop(local_file);

    let bytes_downloaded = match transfer_result {
        Ok(bytes) => {
            sftp.close(&handle)
                .map_err(|e| format!("SFTP close failed: {e}"))?;
            bytes
        }
        Err(err) => {
            if err == "Download cancelled" {
                sftp.set_timeout(SFTP_CANCEL_CLOSE_TIMEOUT.as_secs().max(1));
                let _ = sftp.close(&handle);
            }
            return Err(err);
        }
    };

    if file_size > 0 && bytes_downloaded != file_size {
        return Err(format!(
            "SFTP incomplete transfer: got {bytes_downloaded} of {file_size} bytes"
        ));
    }

    if file_size == 0 {
        total.store(bytes_downloaded, Ordering::Relaxed);
    }
    completed.store(bytes_downloaded, Ordering::Relaxed);
    speed.store(0, Ordering::Relaxed);
    connections.store(0, Ordering::Relaxed);
    Ok(())
}

fn load_private_key(source: &str, passphrase: Option<&str>) -> Result<PrivateKey, String> {
    let pem_content = if is_pasted_private_key(source) {
        source.to_string()
    } else {
        let home_relative = source
            .strip_prefix("~/")
            .or_else(|| source.strip_prefix("~\\"));
        let path = match (home_relative, dirs::home_dir()) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(source),
        };

        fs::read_to_string(&path)
            .map_err(|e| format!("Failed to read SSH key file '{}': {e}", path.display()))?
    };

    russh::keys::decode_secret_key(&pem_content, passphrase)
        .map_err(|e| format!("Failed to decode SSH key: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(offset: u64, requested_len: usize, data: &[u8]) -> SftpReadChunk {
        SftpReadChunk {
            offset,
            requested_len,
            data: data.to_vec(),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "risuko-sftp-download-{tag}-{}-{}",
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
    fn ordered_chunk_buffer_waits_for_missing_offsets() {
        let mut buffer = OrderedChunkBuffer::new(0);
        buffer.push(chunk(4, 4, b"efgh"));

        assert!(buffer.pop_ready().is_none());

        buffer.push(chunk(0, 4, b"abcd"));
        assert_eq!(buffer.pop_ready().as_deref(), Some(&b"abcd"[..]));
        assert_eq!(buffer.pop_ready().as_deref(), Some(&b"efgh"[..]));
        assert!(buffer.pop_ready().is_none());
    }

    #[test]
    fn short_read_gap_requests_only_the_missing_range() {
        let c = chunk(64, 16, b"abcd");

        assert_eq!(short_read_gap(&c, 100), Some((68, 12)));
        assert_eq!(short_read_gap(&c, 68), None);
        assert_eq!(short_read_gap(&chunk(64, 4, b"abcd"), 100), None);
    }

    #[test]
    fn next_sftp_read_len_caps_to_remaining_known_size() {
        assert_eq!(next_sftp_read_len(100, 0, BUF_SIZE), Some(100));
        assert_eq!(next_sftp_read_len(100, 99, BUF_SIZE), Some(1));
        assert_eq!(next_sftp_read_len(100, 100, BUF_SIZE), None);
        assert_eq!(next_sftp_read_len(0, u64::MAX, BUF_SIZE), Some(BUF_SIZE));
        assert_eq!(next_sftp_read_len(1 << 20, 0, 32 * 1024), Some(32 * 1024));
        assert_eq!(next_sftp_read_len(0, 0, 32 * 1024), Some(32 * 1024));
    }

    struct FailingFlushWriter;

    impl Write for FailingFlushWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("disk full"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn sftp_read_loop_flushes_buffered_bytes_on_read_error() {
        let dir = temp_dir("flush-read-error");
        let part_path = dir.join("file.bin.part");
        let raw_file = fs::File::create(&part_path).unwrap();
        let mut local_file = BufWriter::with_capacity(WRITE_BUF_SIZE, raw_file);
        let completed = Arc::new(AtomicU64::new(0));
        let speed = AtomicU64::new(0);
        let cancel = CancelToken::new();
        let throttle = Throttle::new(Arc::new(RateLimiter::new(0)), Arc::new(RateLimiter::new(0)));

        let result = run_sftp_read_loop(
            |offset, len| {
                if offset == 0 {
                    Ok(chunk(0, len, b"buffered-sftp-bytes"))
                } else {
                    Err("SFTP read error: connection reset".to_string())
                }
            },
            &mut local_file,
            38,
            0,
            19,
            completed.as_ref(),
            &speed,
            &cancel,
            &throttle,
            None,
        );
        drop(local_file);

        assert_eq!(result, Err("SFTP read error: connection reset".to_string()));
        assert_eq!(completed.load(Ordering::Relaxed), 19);
        assert_eq!(fs::read(&part_path).unwrap(), b"buffered-sftp-bytes");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sftp_read_loop_flushes_buffered_bytes_on_cancel() {
        let dir = temp_dir("flush-cancel");
        let part_path = dir.join("file.bin.part");
        let raw_file = fs::File::create(&part_path).unwrap();
        let mut local_file = BufWriter::with_capacity(WRITE_BUF_SIZE, raw_file);
        let completed = Arc::new(AtomicU64::new(0));
        let speed = AtomicU64::new(0);
        let cancel = CancelToken::new();
        let throttle = Throttle::new(Arc::new(RateLimiter::new(0)), Arc::new(RateLimiter::new(0)));

        let result = run_sftp_read_loop(
            |offset, len| {
                if offset == 0 {
                    Ok(chunk(0, len, b"before-cancel"))
                } else {
                    cancel.cancel();
                    Err("Download cancelled".to_string())
                }
            },
            &mut local_file,
            26,
            0,
            13,
            completed.as_ref(),
            &speed,
            &cancel,
            &throttle,
            None,
        );
        drop(local_file);

        assert_eq!(result, Err("Download cancelled".to_string()));
        assert_eq!(completed.load(Ordering::Relaxed), 13);
        assert_eq!(fs::read(&part_path).unwrap(), b"before-cancel");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sftp_read_loop_propagates_flush_failure_on_error() {
        let mut local_file = BufWriter::with_capacity(WRITE_BUF_SIZE, FailingFlushWriter);
        let completed = Arc::new(AtomicU64::new(0));
        let speed = AtomicU64::new(0);
        let cancel = CancelToken::new();
        let throttle = Throttle::new(Arc::new(RateLimiter::new(0)), Arc::new(RateLimiter::new(0)));

        let result = run_sftp_read_loop(
            |offset, len| {
                if offset == 0 {
                    Ok(chunk(0, len, b"buffered"))
                } else {
                    Err("SFTP read error: reset".to_string())
                }
            },
            &mut local_file,
            16,
            0,
            8,
            completed.as_ref(),
            &speed,
            &cancel,
            &throttle,
            None,
        );

        assert!(
            result
                .as_ref()
                .err()
                .is_some_and(|err| err.starts_with("Failed to flush:")),
            "{result:?}"
        );
    }

    #[derive(Default)]
    struct DeferredWriteErrorWriter {
        write_calls: usize,
        flush_calls: usize,
        fail_next_write: bool,
        written: Vec<u8>,
    }

    impl Write for DeferredWriteErrorWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.write_calls += 1;
            if self.write_calls == 1 {
                self.fail_next_write = true;
                return Ok(buf.len());
            }
            if self.fail_next_write {
                self.fail_next_write = false;
                return Err(io::Error::other("disk full"));
            }
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flush_calls += 1;
            Ok(())
        }
    }

    #[test]
    fn sftp_read_loop_does_not_flush_newer_bytes_after_write_error() {
        let mut local_file = BufWriter::with_capacity(16, DeferredWriteErrorWriter::default());
        let completed = AtomicU64::new(0);
        let speed = AtomicU64::new(0);
        let cancel = CancelToken::new();
        let throttle = Throttle::new(Arc::new(RateLimiter::new(0)), Arc::new(RateLimiter::new(0)));

        let err = run_sftp_read_loop(
            |offset, len| {
                let bytes: &[u8] = match offset {
                    0 => b"0123456789",
                    10 => b"abcdefghij",
                    20 => b"klmnopqrst",
                    _ => b"",
                };
                Ok(chunk(offset, len, &bytes[..len.min(bytes.len())]))
            },
            &mut local_file,
            30,
            0,
            10,
            &completed,
            &speed,
            &cancel,
            &throttle,
            None,
        )
        .unwrap_err();

        assert_eq!(err, "Failed to write: disk full");
        let inner = local_file.get_ref();
        assert_eq!(inner.write_calls, 2);
        assert_eq!(inner.flush_calls, 0);
        assert!(
            inner.written.is_empty(),
            "newer buffered bytes must not be flushed after a write error"
        );
    }
}
