//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/ftp/ftp_download.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：tokio 文件/流 → std::fs/Read/Write + BufWriter；tokio::time::timeout 由 FtpClient 内部控制超时承担；
//! CancellationToken → 本地 `mirror::CancelToken`；Throttle/RateLimiter → 本地 `limits`；
//! HTTP/SOCKS5 代理桥按上游 `proxy_bridge` 结构移植为阻塞版本地回环桥接线程：
//! 控制连接与每个 PASV/EPSV 数据连接都先连本地桥，再带一次性 token 由桥内线程拨号代理隧道；
//! 上游 FTPS 隐式 990 不支持代理、显式 AUTH TLS 走代理桥的规则保持不变；saved_login 已接入。

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use super::ftp::{FtpProtocol, FtpUri};
use super::ftp_client::{DataStream, FtpClient, FtpError, Mode};
use super::http;
use super::limits::{RateLimiter, SpeedEma, Throttle};
use super::mirror::{CancelToken, Mutex as RisukoMutex};
use super::part_claim::{claim_or_rename, PartClaim};
use super::proxy::ProxyConnector;
use super::resume_meta::{self, ResumeMeta};

const PART_SUFFIX: &str = ".part";
const BUF_SIZE: usize = 64 * 1024;
const WRITE_BUF_SIZE: usize = 256 * 1024;
const PROXY_BRIDGE_TOKEN_LEN: usize = 16;
const PROXY_BRIDGE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
const PROXY_BRIDGE_TOKEN_READ_TIMEOUT: Duration = Duration::from_secs(2);

fn copy_ftp_stream_to_file<R: Read, W: Write>(
    data_stream: &mut R,
    file: &mut BufWriter<W>,
    resume_offset: u64,
    completed: &AtomicU64,
    speed: &AtomicU64,
    cancel_token: &CancelToken,
    throttle: &Throttle,
) -> Result<u64, String> {
    let mut bytes_downloaded = resume_offset;
    let mut buf = vec![0u8; BUF_SIZE];
    let mut last_speed_time = Instant::now();
    let mut interval_bytes: u64 = 0;
    let mut ema = SpeedEma::new();

    let transfer_result: Result<(), String> = loop {
        if cancel_token.is_cancelled() {
            break Err("Download cancelled".to_string());
        }
        let n = match data_stream.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) => break Err(format!("FTP read error: {e}")),
        };
        if cancel_token.is_cancelled() {
            break Err("Download cancelled".to_string());
        }
        throttle.acquire(n);
        if let Err(e) = file.write_all(&buf[..n]) {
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
    };

    let flush_result = file.flush().map_err(|e| format!("Failed to flush: {e}"));

    match (transfer_result, flush_result) {
        (Ok(()), Ok(())) => Ok(bytes_downloaded),
        (Ok(()), Err(flush_err)) => Err(flush_err),
        (Err(_), Err(flush_err)) => Err(flush_err),
        (Err(err), Ok(())) => Err(err),
    }
}

fn non_transient_refusal(error: &FtpError) -> bool {
    let FtpError::UnexpectedResponse(response) = error else {
        return false;
    };
    response.body.first() != Some(&b'4')
}

#[allow(clippy::too_many_arguments)]
pub fn run_ftp_ftps_download(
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
        "Starting FTP{} download: host={}, path={}",
        if parsed.protocol == FtpProtocol::Ftps {
            "S"
        } else {
            ""
        },
        parsed.host,
        parsed.path,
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

    let (user, password) = match super::saved_login::for_download(options, parsed)? {
        Some(login) => (login.user, login.password.unwrap_or_default()),
        None => (
            parsed
                .user
                .clone()
                .or_else(|| option_str(options, "ftp-user"))
                .unwrap_or_else(|| "anonymous".to_string()),
            parsed
                .password
                .clone()
                .or_else(|| option_str(options, "ftp-passwd"))
                .unwrap_or_else(|| "risuko@".to_string()),
        ),
    };

    let throttle = Throttle::new(global_limiter, task_limiter);
    let http_proxy = super::util::http_proxy_from_options(options)?;
    let control_proxy = proxy_for_target(http_proxy, &parsed.host, parsed.port);

    let job = FtpJob {
        parsed,
        options,
        part_path: &output.part_path,
        user: &user,
        password: &password,
        control_proxy,
        total: &total,
        completed: &completed,
        speed: &speed,
        connections: &connections,
        cancel_token: &cancel_token,
        throttle: &throttle,
    };
    retry_transient(options, &cancel_token, || ftp_attempt(&job))?;

    let bytes_done = completed.load(Ordering::Relaxed);
    if total.load(Ordering::Relaxed) == 0 {
        total.store(bytes_done, Ordering::Relaxed);
    }
    speed.store(0, Ordering::Relaxed);
    connections.store(0, Ordering::Relaxed);

    http::verify_checksum_option(&output.part_path, options)?;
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
    eprintln!("FTP download complete: {}", final_path.display());
    Ok(final_path)
}

struct FtpJob<'a> {
    parsed: &'a FtpUri,
    options: &'a Map<String, Value>,
    part_path: &'a Path,
    user: &'a str,
    password: &'a str,
    control_proxy: Option<ProxyConnector>,
    total: &'a Arc<AtomicU64>,
    completed: &'a Arc<AtomicU64>,
    speed: &'a Arc<AtomicU64>,
    connections: &'a Arc<AtomicU32>,
    cancel_token: &'a CancelToken,
    throttle: &'a Throttle,
}

fn ftp_attempt(job: &FtpJob<'_>) -> Result<(), String> {
    let parsed = job.parsed;
    let options = job.options;
    let part_path = job.part_path;
    let total = job.total;
    let completed = job.completed;
    let speed = job.speed;
    let connections = job.connections;
    let cancel_token = job.cancel_token;
    let throttle = job.throttle;
    let (user, password) = (job.user, job.password);
    let addr = host_port(&parsed.host, parsed.port);
    let file_size = total.load(Ordering::Relaxed);
    let control_proxy = job.control_proxy.clone();
    let ipv6 = parsed.host.contains(':');

    let mut ftp = if parsed.protocol == FtpProtocol::Ftps {
        let verify_cert = options
            .get("check-certificate")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if !verify_cert {
            eprintln!(
                "FTPS certificate verification disabled (check-certificate=false) for {}",
                parsed.host
            );
        }
        if parsed.port == 990 && control_proxy.is_some() {
            return Err("FTPS implicit proxying is unsupported".to_string());
        }
        let mut ftp = if parsed.port == 990 {
            FtpClient::connect_secure_implicit(&addr, &parsed.host, !verify_cert)
                .map_err(|e| format!("FTPS implicit connect failed: {e}"))?
        } else {
            let control = match control_proxy.clone() {
                Some(proxy) => {
                    let bridge = proxy_bridge(proxy, parsed.host.clone(), parsed.port)
                        .map_err(|e| format!("FTPS proxy bridge failed: {e}"))?;
                    bridge
                        .connect()
                        .map_err(|e| format!("FTPS proxy connect failed: {e}"))?
                }
                None => TcpStream::connect(&addr)
                    .map_err(|e| format!("FTPS explicit connect failed: {e}"))?,
            };
            let plain = FtpClient::connect_with_stream(control)
                .map_err(|e| format!("FTPS explicit connect failed: {e}"))?;
            plain
                .into_secure(&parsed.host, !verify_cert)
                .map_err(|e| format!("FTPS AUTH TLS failed: {e}"))?
        };
        ftp.set_passive_nat_workaround(true);
        if ipv6 {
            ftp.set_mode(Mode::ExtendedPassive);
        }
        if let Some(proxy) = control_proxy.clone() {
            ftp.set_passive_stream_builder(passive_proxy_builder(proxy, parsed.host.clone()));
        }
        ftp.login(user, password)
            .map_err(|e| format!("FTP login failed: {e}"))?;
        ftp
    } else {
        let mut ftp = if let Some(proxy) = control_proxy.clone() {
            let bridge = proxy_bridge(proxy, parsed.host.clone(), parsed.port)
                .map_err(|e| format!("FTP proxy bridge failed: {e}"))?;
            let control = bridge
                .connect()
                .map_err(|e| format!("FTP connect failed: {e}"))?;
            FtpClient::connect_with_stream(control)
                .map_err(|e| format!("FTP connect failed: {e}"))?
        } else {
            FtpClient::connect(&addr).map_err(|e| format!("FTP connect failed: {e}"))?
        };
        ftp.set_passive_nat_workaround(true);
        if ipv6 {
            ftp.set_mode(Mode::ExtendedPassive);
        }
        if let Some(proxy) = control_proxy {
            ftp.set_passive_stream_builder(passive_proxy_builder(proxy, parsed.host.clone()));
        }
        ftp.login(user, password)
            .map_err(|e| format!("FTP login failed: {e}"))?;
        ftp
    };

    ftp_transfer(
        &mut ftp,
        parsed,
        part_path,
        file_size,
        total,
        completed,
        speed,
        connections,
        cancel_token,
        throttle,
    )
}

#[allow(clippy::too_many_arguments)]
fn ftp_transfer(
    ftp: &mut FtpClient,
    parsed: &FtpUri,
    part_path: &Path,
    file_size: u64,
    total: &AtomicU64,
    completed: &AtomicU64,
    speed: &AtomicU64,
    connections: &AtomicU32,
    cancel_token: &CancelToken,
    throttle: &Throttle,
) -> Result<(), String> {
    ftp.binary_mode()
        .map_err(|e| format!("Failed to set binary mode: {e}"))?;

    let remote_path = &parsed.path;
    let remote_size = ftp.size(remote_path).unwrap_or(0);
    if remote_size > 0 {
        total.store(remote_size, Ordering::Relaxed);
    }
    let remote_mtime = ftp.mdtm(remote_path).ok();
    let current = ResumeMeta {
        size: (remote_size > 0).then_some(remote_size),
        mtime: remote_mtime,
        ..Default::default()
    };

    connections.store(1, Ordering::Relaxed);

    let existing_size = if part_path.exists() {
        fs::metadata(part_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    let existing_size = if resume_meta::should_restart(part_path, existing_size, &current) {
        eprintln!("FTP remote file changed since the partial was started; restarting from 0");
        let _ = fs::remove_file(part_path);
        resume_meta::delete(part_path);
        0
    } else {
        existing_size
    };

    let effective_size = if remote_size > 0 {
        remote_size
    } else {
        file_size
    };
    if existing_size > 0 && effective_size > 0 && existing_size == effective_size {
        completed.store(existing_size, Ordering::Relaxed);
        eprintln!("FTP .part already complete ({existing_size} bytes), skipping transfer");
        let _ = ftp.quit();
    } else {
        let mut resume_offset =
            if existing_size > 0 && (effective_size == 0 || existing_size < effective_size) {
                match ftp.resume_transfer(existing_size) {
                    Ok(()) => existing_size,
                    Err(e) => {
                        eprintln!("FTP resume not supported: {e}");
                        0
                    }
                }
            } else {
                0
            };

        let mut restart_from_zero = false;
        let mut data_stream = match ftp.retr_as_stream(remote_path) {
            Ok(stream) => Some(stream),
            Err(e) if resume_offset > 0 && non_transient_refusal(&e) => {
                eprintln!(
                    "FTP server refused resuming at byte {resume_offset}, restarting from 0: {e}"
                );
                restart_from_zero = true;
                None
            }
            Err(e) => return Err(format!("FTP RETR failed: {e}")),
        };
        if restart_from_zero {
            resume_offset = 0;
            let _ = ftp.resume_transfer(0);
            data_stream = Some(
                ftp.retr_as_stream(remote_path)
                    .map_err(|e| format!("FTP RETR failed: {e}"))?,
            );
        }
        let mut data_stream = data_stream.expect("data stream initialized");
        if resume_offset > 0 {
            completed.store(resume_offset, Ordering::Relaxed);
            eprintln!("Resuming FTP download from byte {resume_offset}");
        }

        let raw_file = if resume_offset > 0 {
            OpenOptions::new()
                .write(true)
                .append(true)
                .open(part_path)
                .map_err(|e| format!("Failed to open part file: {e}"))?
        } else {
            File::create(part_path).map_err(|e| format!("Failed to create part file: {e}"))?
        };
        let mut file = BufWriter::with_capacity(WRITE_BUF_SIZE, raw_file);
        if resume_offset == 0 {
            let _ = resume_meta::save(part_path, &current);
        }

        let transfer = copy_ftp_stream_to_file(
            &mut data_stream,
            &mut file,
            resume_offset,
            completed,
            speed,
            cancel_token,
            throttle,
        );
        drop(file);
        let bytes_downloaded = transfer?;

        let finished = ftp.finish_stream(data_stream).map_err(|e| e.to_string());
        if let Err(e) = finished {
            if remote_size > 0 && bytes_downloaded == remote_size {
                eprintln!("FTP finalize failed after a complete transfer: {e}");
            } else {
                return Err(format!("FTP finalize failed: {e}"));
            }
        }
        if remote_size > 0 && bytes_downloaded != remote_size {
            return Err(format!(
                "FTP incomplete transfer: got {bytes_downloaded} of {remote_size} bytes"
            ));
        }
        let _ = ftp.quit();
    }
    Ok(())
}

pub(crate) fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub(crate) struct ClaimedOutput {
    pub filename: String,
    pub part_path: PathBuf,
    pub auto_rename: bool,
    _claim: PartClaim,
}

pub(crate) fn part_path_for(dir_path: &Path, filename: &str) -> PathBuf {
    if filename.ends_with(PART_SUFFIX) {
        dir_path.join(filename)
    } else {
        dir_path.join(format!("{filename}{PART_SUFFIX}"))
    }
}

pub(crate) fn claim_output(
    dir_path: &Path,
    remote_path: &str,
    out: &str,
    options: &Map<String, Value>,
    cancel_token: &CancelToken,
    adopted_filename: &RisukoMutex<Option<String>>,
) -> Result<ClaimedOutput, String> {
    let mut filename = output_filename(remote_path, out);
    let mut part_path = part_path_for(dir_path, &filename);
    let auto_rename = options
        .get("auto-file-renaming")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let (claim, renamed) = claim_or_rename(
        dir_path,
        &filename,
        &part_path,
        options,
        auto_rename,
        cancel_token,
    )?;
    if let Some(renamed) = renamed {
        *adopted_filename.lock() = Some(renamed.filename.clone());
        filename = renamed.filename;
        part_path = renamed.part_path;
    }
    Ok(ClaimedOutput {
        filename,
        part_path,
        auto_rename,
        _claim: claim,
    })
}

pub(crate) fn output_filename(path: &str, out: &str) -> String {
    let raw = if out.is_empty() {
        basename_from_ftp_path(path)
    } else {
        out.to_string()
    };
    super::filename::safe_filename(&raw, "download")
}

fn proxy_for_target(
    proxy: Option<ProxyConnector>,
    host: &str,
    port: u16,
) -> Option<ProxyConnector> {
    proxy.filter(|connector| {
        !connector
            .no_proxy()
            .is_some_and(|bypass| bypass.matches_host_port(host, Some(port)))
    })
}

fn passive_proxy_builder(
    proxy: ProxyConnector,
    host: String,
) -> impl Fn(SocketAddr) -> Result<TcpStream, FtpError> + Send + Sync + 'static {
    move |remote| {
        let bridge = proxy_bridge(proxy.clone(), host.clone(), remote.port())
            .map_err(FtpError::ConnectionError)?;
        bridge.connect().map_err(FtpError::ConnectionError)
    }
}

pub(super) struct ProxyBridge {
    endpoint: SocketAddr,
    token: [u8; PROXY_BRIDGE_TOKEN_LEN],
    ready: mpsc::Receiver<io::Result<()>>,
}

impl ProxyBridge {
    fn wait_ready(self) -> io::Result<()> {
        self.ready
            .recv_timeout(PROXY_BRIDGE_ACCEPT_TIMEOUT)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "FTP proxy bridge did not become ready",
                )
            })?
    }

    fn connect(self) -> io::Result<TcpStream> {
        let mut stream = TcpStream::connect_timeout(&self.endpoint, PROXY_BRIDGE_ACCEPT_TIMEOUT)?;
        stream.write_all(&self.token)?;
        stream.flush()?;
        self.wait_ready()?;
        Ok(stream)
    }
}

fn bridge_copy_bidirectional(mut local: TcpStream, mut tunnel: super::proxy::BlockingTunnelStream) {
    let Ok(mut local_write) = local.try_clone() else {
        return;
    };
    let Ok(mut tunnel_write) = tunnel.try_clone() else {
        return;
    };
    let upstream_to_local = std::thread::spawn(move || {
        let _ = io::copy(&mut tunnel, &mut local_write);
        let _ = local_write.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut local, &mut tunnel_write);
    let _ = tunnel_write.shutdown(Shutdown::Write);
    let _ = upstream_to_local.join();
}

pub(super) fn proxy_bridge(
    proxy: ProxyConnector,
    host: String,
    port: u16,
) -> io::Result<ProxyBridge> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = listener.local_addr()?;
    let token = *uuid::Uuid::new_v4().as_bytes();
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let _ = std::thread::Builder::new()
        .name("risuko-ftp-proxy-bridge".to_string())
        .spawn(move || {
            let deadline = Instant::now() + PROXY_BRIDGE_ACCEPT_TIMEOUT;
            let mut local = loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = ready_tx.send(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "FTP proxy bridge accept timed out",
                    )));
                    return;
                }
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = stream.set_read_timeout(Some(PROXY_BRIDGE_TOKEN_READ_TIMEOUT));
                let mut presented = [0u8; PROXY_BRIDGE_TOKEN_LEN];
                if stream.read_exact(&mut presented).is_ok() && presented == token {
                    break stream;
                }
            };
            let _ = local.set_read_timeout(None);
            match proxy.connect_tcp_blocking(&host, port) {
                Ok(tunnel) => {
                    if ready_tx.send(Ok(())).is_ok() {
                        bridge_copy_bidirectional(local, tunnel);
                    }
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            }
        });
    Ok(ProxyBridge {
        endpoint,
        token,
        ready: ready_rx,
    })
}

fn option_u64(options: &Map<String, Value>, key: &str) -> Option<u64> {
    match options.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub(crate) fn option_str(options: &Map<String, Value>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn is_transient_error(error: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "FTP read error",
        "FTP connect failed",
        "FTP proxy",
        "FTP incomplete",
        "FTP control timed out",
        "FTPS explicit connect failed",
        "FTPS implicit connect failed",
        "FTPS proxy",
        "FTPS AUTH TLS failed",
        "SSH connect failed",
        "SFTP proxy connect failed",
        "SFTP read error",
        "SFTP incomplete",
    ];
    PREFIXES.iter().any(|prefix| error.starts_with(prefix))
}

pub(crate) fn retry_transient<F>(
    options: &Map<String, Value>,
    cancel_token: &CancelToken,
    mut attempt: F,
) -> Result<(), String>
where
    F: FnMut() -> Result<(), String>,
{
    let max_tries = option_u64(options, "max-tries").unwrap_or(5);
    let wait = Duration::from_secs(option_u64(options, "retry-wait").unwrap_or(0).max(1));
    let mut tries: u64 = 0;
    loop {
        if cancel_token.is_cancelled() {
            return Err("Download cancelled".to_string());
        }
        let outcome = attempt();
        let error = match outcome {
            Ok(()) => {
                if cancel_token.is_cancelled() {
                    return Err("Download cancelled".to_string());
                }
                return Ok(());
            }
            Err(error) => error,
        };
        if cancel_token.is_cancelled() && !is_transient_error(&error) {
            return Err(error);
        }
        if cancel_token.is_cancelled() {
            return Err("Download cancelled".to_string());
        }
        tries += 1;
        if !is_transient_error(&error) || (max_tries != 0 && tries >= max_tries) {
            return Err(error);
        }
        if cancel_token.is_cancelled() {
            return Err("Download cancelled".to_string());
        }
        eprintln!("Transfer attempt {tries} failed ({error}), retrying in {wait:?}");
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if cancel_token.is_cancelled() {
                return Err("Download cancelled".to_string());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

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
        http::dedup_path(dir_path, &final_name)
    } else {
        dir_path.join(&final_name)
    };
    if part_path != final_path {
        if let Err(e) = fs::rename(part_path, &final_path) {
            if auto_rename {
                let _ = fs::remove_file(&final_path);
            }
            return Err(format!("Failed to rename: {e}"));
        }
    }
    Ok(final_path)
}

pub(crate) fn basename_from_ftp_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(idx) if !trimmed[idx + 1..].is_empty() => trimmed[idx + 1..].to_string(),
        _ => "download".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::risuko::part_claim::RESERVED_PARTS_OPTION;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "risuko-ftpdl-{tag}-{}-{}",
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
    fn another_downloads_partial_is_left_alone() {
        let dir = temp_dir("reserved");
        let theirs = dir.join("file.bin.part");
        fs::write(&theirs, b"paused elsewhere").unwrap();
        let mut options = Map::new();
        options.insert(
            RESERVED_PARTS_OPTION.into(),
            serde_json::json!([theirs.to_string_lossy()]),
        );
        let cancel = CancelToken::new();
        let adopted = RisukoMutex::new(None);

        let output = claim_output(&dir, "/pub/file.bin", "", &options, &cancel, &adopted).unwrap();
        assert_eq!(output.filename, "file.1.bin");
        assert_eq!(output.part_path, dir.join("file.1.bin.part"));
        assert_eq!(adopted.lock().as_deref(), Some("file.1.bin"));
        assert_eq!(fs::read(&theirs).unwrap(), b"paused elsewhere");

        options.insert("auto-file-renaming".into(), Value::Bool(false));
        assert!(claim_output(&dir, "/pub/file.bin", "", &options, &cancel, &adopted).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_downloads_own_partial_is_resumed_and_a_second_writer_is_renamed() {
        let dir = temp_dir("resume");
        fs::write(dir.join("file.bin.part"), b"mine").unwrap();
        let cancel = CancelToken::new();
        let adopted = RisukoMutex::new(None);
        let none = Map::new();

        let first = claim_output(&dir, "/pub/file.bin", "", &none, &cancel, &adopted).unwrap();
        assert_eq!(first.filename, "file.bin");
        assert!(first.auto_rename);
        assert_eq!(*adopted.lock(), None);

        let second = claim_output(&dir, "/pub/file.bin", "", &none, &cancel, &adopted).unwrap();
        assert_eq!(second.filename, "file.1.bin");
        drop(first);
        let named =
            claim_output(&dir, "/pub/file.bin", "kept.iso", &none, &cancel, &adopted).unwrap();
        assert_eq!(named.part_path, dir.join("kept.iso.part"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_port_brackets_ipv6_literals() {
        assert_eq!(host_port("example.com", 21), "example.com:21");
        assert_eq!(host_port("2001:db8::1", 21), "[2001:db8::1]:21");
    }

    #[test]
    fn output_filename_is_a_single_safe_component() {
        let name = output_filename("/x/..\\..\\evil:name.exe", "");
        assert!(!name.contains(['\\', '/', ':']), "{name}");
        assert_eq!(output_filename("/a/b/file.bin", ""), "file.bin");
        assert_eq!(output_filename("/a/b/file.bin", "../x/y.bin"), "_x_y.bin");
        assert_eq!(output_filename("/a/CON", ""), "download");
    }

    #[test]
    fn finalize_never_overwrites_existing_output() {
        let dir = temp_dir("fin");
        fs::write(dir.join("a.bin"), b"old").unwrap();
        fs::write(dir.join("a.bin.part"), b"new").unwrap();
        let out = finalize_download(&dir.join("a.bin.part"), "a.bin", &dir, true).unwrap();
        assert_eq!(out, dir.join("a.1.bin"));
        assert_eq!(fs::read(dir.join("a.bin")).unwrap(), b"old");
        assert_eq!(fs::read(&out).unwrap(), b"new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_connection_errors_are_retried() {
        assert!(is_transient_error("FTP read error: reset"));
        assert!(is_transient_error("FTP connect failed: refused"));
        assert!(!is_transient_error("FTP login failed: 530"));
        assert!(!is_transient_error("Download cancelled"));
    }

    #[test]
    fn only_non_transient_refusals_restart_a_resumed_retr() {
        use crate::engines::risuko::ftp_client::Response;
        let reply = |code: u16, line: &str| {
            FtpError::UnexpectedResponse(Response::new(code, line.as_bytes().to_vec()))
        };
        assert!(non_transient_refusal(&reply(
            502,
            "502 REST not implemented\r\n"
        )));
        assert!(non_transient_refusal(&reply(
            554,
            "554 Invalid REST parameter\r\n"
        )));
        assert!(non_transient_refusal(&reply(
            550,
            "550 Restart not allowed\r\n"
        )));
        assert!(non_transient_refusal(&reply(200, "200 REST ignored\r\n")));
        assert!(!non_transient_refusal(&reply(
            425,
            "425 Can't open data connection\r\n"
        )));
        assert!(!non_transient_refusal(&reply(421, "421 Timeout\r\n")));
        assert!(!non_transient_refusal(&FtpError::ConnectionError(
            io::Error::from(io::ErrorKind::ConnectionReset)
        )));
        assert!(!non_transient_refusal(&FtpError::BadResponse));
    }

    #[test]
    fn retry_transient_stops_on_fatal_and_exhausts_tries() {
        let mut options = Map::new();
        options.insert("max-tries".into(), Value::from(2));
        options.insert("retry-wait".into(), Value::from(1));
        let token = CancelToken::new();
        let calls = AtomicU32::new(0);
        let result = retry_transient(&options, &token, || {
            calls.fetch_add(1, Ordering::Relaxed);
            Err("FTP login failed: 530".to_string())
        });
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn retry_transient_retries_permanent_and_recovers() {
        let mut options = Map::new();
        options.insert("max-tries".into(), Value::from(3));
        options.insert("retry-wait".into(), Value::from(1));
        let token = CancelToken::new();
        let calls = AtomicU32::new(0);
        let result = retry_transient(&options, &token, || {
            let n = calls.fetch_add(1, Ordering::Relaxed);
            if n == 0 {
                Err("FTP connect failed: reset".to_string())
            } else {
                Ok(())
            }
        });
        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    struct ChunkThenErrorReader {
        first: Option<Vec<u8>>,
        cancelled: Option<CancelToken>,
    }

    impl Read for ChunkThenErrorReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(chunk) = self.first.take() {
                buf[..chunk.len()].copy_from_slice(&chunk);
                return Ok(chunk.len());
            }
            if let Some(token) = &self.cancelled {
                token.cancel();
                return Err(io::Error::new(io::ErrorKind::Other, "interrupted"));
            }
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset"))
        }
    }

    #[test]
    fn copy_ftp_stream_flushes_buffered_bytes_on_read_error() {
        let dir = temp_dir("copyerr");
        let part_path = dir.join("file.bin.part");
        let raw = File::create(&part_path).unwrap();
        let mut file = BufWriter::with_capacity(WRITE_BUF_SIZE, raw);
        let mut reader = ChunkThenErrorReader {
            first: Some(b"hello buffered ftp".to_vec()),
            cancelled: None,
        };
        let completed = AtomicU64::new(0);
        let speed = AtomicU64::new(0);
        let cancel = CancelToken::new();
        let throttle = Throttle::new(
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RateLimiter::unlimited()),
        );
        let err = copy_ftp_stream_to_file(
            &mut reader,
            &mut file,
            0,
            &completed,
            &speed,
            &cancel,
            &throttle,
        )
        .unwrap_err();
        drop(file);
        assert!(err.starts_with("FTP read error:"), "{err}");
        assert_eq!(completed.load(Ordering::Relaxed), 18);
        assert_eq!(fs::read(&part_path).unwrap(), b"hello buffered ftp");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn downloads_over_local_ftp_server_e2e() {
        use std::io::BufRead;
        use std::net::TcpListener;
        let payload: &'static [u8] = b"hello ftp download payload";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"220 ready\r\n").unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut data_listener: Option<TcpListener> = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let cmd = line.trim().to_string();
                let upper = cmd.to_ascii_uppercase();
                if upper.starts_with("USER ") {
                    stream.write_all(b"331 password\r\n").unwrap();
                } else if upper.starts_with("PASS ") {
                    stream.write_all(b"230 logged in\r\n").unwrap();
                } else if upper.starts_with("TYPE ") {
                    stream.write_all(b"200 binary\r\n").unwrap();
                } else if upper.starts_with("SIZE ") {
                    stream
                        .write_all(format!("213 {}\r\n", payload.len()).as_bytes())
                        .unwrap();
                } else if upper.starts_with("MDTM ") {
                    stream.write_all(b"213 20240102030405\r\n").unwrap();
                } else if upper.starts_with("EPSV") {
                    let l = TcpListener::bind("127.0.0.1:0").unwrap();
                    let port = l.local_addr().unwrap().port();
                    data_listener = Some(l);
                    stream
                        .write_all(
                            format!("229 Entering Extended Passive Mode (|||{port}|)\r\n")
                                .as_bytes(),
                        )
                        .unwrap();
                } else if upper.starts_with("PASV") {
                    let l = TcpListener::bind("127.0.0.1:0").unwrap();
                    let port = l.local_addr().unwrap().port();
                    data_listener = Some(l);
                    stream
                        .write_all(
                            format!(
                                "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                port / 256,
                                port % 256
                            )
                            .as_bytes(),
                        )
                        .unwrap();
                } else if upper.starts_with("RETR ") {
                    stream.write_all(b"150 opening data\r\n").unwrap();
                    if let Some(l) = data_listener.take() {
                        let (mut data, _) = l.accept().unwrap();
                        data.write_all(payload).unwrap();
                    }
                    stream.write_all(b"226 transfer complete\r\n").unwrap();
                } else if upper.starts_with("REST ") {
                    stream.write_all(b"350 restart ok\r\n").unwrap();
                } else if upper.starts_with("QUIT") {
                    stream.write_all(b"221 bye\r\n").unwrap();
                    break;
                } else {
                    stream.write_all(b"500 unknown\r\n").unwrap();
                }
            }
        });
        let dir = temp_dir("e2e");
        let uri = format!("ftp://127.0.0.1:{}/pub/file.bin", addr.port());
        let parsed = crate::engines::risuko::ftp::parse_ftp_uri(&uri).unwrap();
        let total = Arc::new(AtomicU64::new(0));
        let completed = Arc::new(AtomicU64::new(0));
        let speed = Arc::new(AtomicU64::new(0));
        let connections = Arc::new(AtomicU32::new(0));
        let adopted = Arc::new(RisukoMutex::new(None));
        let out = run_ftp_ftps_download(
            &parsed,
            dir.to_str().unwrap(),
            "",
            &Map::new(),
            total.clone(),
            completed.clone(),
            speed.clone(),
            connections.clone(),
            CancelToken::new(),
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RateLimiter::unlimited()),
            adopted,
        )
        .unwrap();
        assert_eq!(out, dir.join("file.bin"));
        assert_eq!(fs::read(&out).unwrap(), payload);
        assert!(!dir.join("file.bin.part").exists());
        assert_eq!(completed.load(Ordering::Relaxed), payload.len() as u64);
        assert_eq!(total.load(Ordering::Relaxed), payload.len() as u64);
        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn downloads_over_http_connect_proxy_control_and_data_e2e() {
        use std::io::{BufRead, Read, Write as IoWrite};
        use std::net::TcpListener;
        let payload: &'static [u8] = b"hello ftp over http connect proxy";
        let ftp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ftp_addr = ftp_listener.local_addr().unwrap();
        let ftp_server = std::thread::spawn(move || {
            let (mut stream, _) = ftp_listener.accept().unwrap();
            stream.write_all(b"220 ready\r\n").unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut data_listener: Option<TcpListener> = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let upper = line.trim().to_ascii_uppercase();
                if upper.starts_with("USER ") {
                    stream.write_all(b"331 password\r\n").unwrap();
                } else if upper.starts_with("PASS ") {
                    stream.write_all(b"230 logged in\r\n").unwrap();
                } else if upper.starts_with("TYPE ") {
                    stream.write_all(b"200 binary\r\n").unwrap();
                } else if upper.starts_with("SIZE ") {
                    stream
                        .write_all(format!("213 {}\r\n", payload.len()).as_bytes())
                        .unwrap();
                } else if upper.starts_with("MDTM ") {
                    stream.write_all(b"213 20240102030405\r\n").unwrap();
                } else if upper.starts_with("EPSV") {
                    let l = TcpListener::bind("127.0.0.1:0").unwrap();
                    let port = l.local_addr().unwrap().port();
                    data_listener = Some(l);
                    stream
                        .write_all(
                            format!("229 Entering Extended Passive Mode (|||{port}|)\r\n")
                                .as_bytes(),
                        )
                        .unwrap();
                } else if upper.starts_with("PASV") {
                    let l = TcpListener::bind("127.0.0.1:0").unwrap();
                    let port = l.local_addr().unwrap().port();
                    data_listener = Some(l);
                    stream
                        .write_all(
                            format!(
                                "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                port / 256,
                                port % 256
                            )
                            .as_bytes(),
                        )
                        .unwrap();
                } else if upper.starts_with("RETR ") {
                    stream.write_all(b"150 opening data\r\n").unwrap();
                    if let Some(l) = data_listener.take() {
                        let (mut data, _) = l.accept().unwrap();
                        data.write_all(payload).unwrap();
                    }
                    stream.write_all(b"226 transfer complete\r\n").unwrap();
                } else if upper.starts_with("REST ") {
                    stream.write_all(b"350 restart ok\r\n").unwrap();
                } else if upper.starts_with("QUIT") {
                    stream.write_all(b"221 bye\r\n").unwrap();
                    break;
                } else {
                    stream.write_all(b"500 unknown\r\n").unwrap();
                }
            }
        });
        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut client, _) = proxy_listener.accept().unwrap();
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        client.read_exact(&mut byte).unwrap();
                        head.push(byte[0]);
                    }
                    let text = String::from_utf8_lossy(&head);
                    let line = text.lines().next().unwrap_or("");
                    let authority = line.split_whitespace().nth(1).unwrap();
                    let mut upstream = std::net::TcpStream::connect(authority).unwrap();
                    client
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .unwrap();
                    let mut client_reader = client.try_clone().unwrap();
                    let mut upstream_writer = upstream.try_clone().unwrap();
                    let upload = std::thread::spawn(move || {
                        let _ = std::io::copy(&mut client_reader, &mut upstream_writer);
                        let _ = upstream_writer.shutdown(std::net::Shutdown::Both);
                    });
                    let _ = std::io::copy(&mut upstream, &mut client);
                    let _ = client.shutdown(std::net::Shutdown::Both);
                    let _ = upload.join();
                });
            }
        });
        let dir = temp_dir("proxy-e2e");
        let uri = format!("ftp://127.0.0.1:{}/pub/file.bin", ftp_addr.port());
        let parsed = crate::engines::risuko::ftp::parse_ftp_uri(&uri).unwrap();
        let mut options = Map::new();
        options.insert(
            "all-proxy".to_string(),
            Value::String(format!("http://{proxy_addr}")),
        );
        let out = run_ftp_ftps_download(
            &parsed,
            dir.to_str().unwrap(),
            "",
            &options,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU32::new(0)),
            CancelToken::new(),
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RisukoMutex::new(None)),
        )
        .unwrap();
        assert_eq!(fs::read(&out).unwrap(), payload);
        proxy.join().unwrap();
        ftp_server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ftps_implicit_990_rejects_proxy_before_connecting() {
        let dir = temp_dir("ftps-implicit-proxy");
        let uri = "ftps://127.0.0.1:990/pub/file.bin";
        let parsed = crate::engines::risuko::ftp::parse_ftp_uri(uri).unwrap();
        let mut options = Map::new();
        options.insert(
            "all-proxy".to_string(),
            Value::String("http://127.0.0.1:9".to_string()),
        );
        let err = run_ftp_ftps_download(
            &parsed,
            dir.to_str().unwrap(),
            "",
            &options,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU32::new(0)),
            CancelToken::new(),
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RisukoMutex::new(None)),
        )
        .unwrap_err();
        assert!(
            err.contains("FTPS implicit proxying is unsupported"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn proxy_for_target_respects_no_proxy_list() {
        let proxy = crate::engines::risuko::proxy::Proxy::all_with_bypass(
            "http://127.0.0.1:8080",
            "localhost,127.0.0.1",
        )
        .unwrap();
        let connector = crate::engines::risuko::proxy::ProxyConnector::from_proxy(proxy);
        assert!(proxy_for_target(Some(connector.clone()), "127.0.0.1", 21).is_none());
        assert!(proxy_for_target(Some(connector), "example.org", 21).is_some());
        assert!(proxy_for_target(None, "example.org", 21).is_none());
    }

    #[test]
    fn resumes_existing_partial_with_rest_and_appends() {
        use std::io::BufRead;
        use std::net::TcpListener;
        let payload: &'static [u8] = b"hello resumed ftp payload";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"220 ready\r\n").unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut data_listener: Option<TcpListener> = None;
            let mut offset = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let upper = line.trim().to_ascii_uppercase();
                if upper.starts_with("USER ") {
                    stream.write_all(b"331 password\r\n").unwrap();
                } else if upper.starts_with("PASS ") {
                    stream.write_all(b"230 logged in\r\n").unwrap();
                } else if upper.starts_with("TYPE ") {
                    stream.write_all(b"200 binary\r\n").unwrap();
                } else if upper.starts_with("SIZE ") {
                    stream
                        .write_all(format!("213 {}\r\n", payload.len()).as_bytes())
                        .unwrap();
                } else if upper.starts_with("MDTM ") {
                    stream.write_all(b"213 20240102030405\r\n").unwrap();
                } else if upper.starts_with("REST ") {
                    offset = upper.trim_start_matches("REST ").trim().parse().unwrap();
                    stream.write_all(b"350 restart ok\r\n").unwrap();
                } else if upper.starts_with("PASV") {
                    let l = TcpListener::bind("127.0.0.1:0").unwrap();
                    let port = l.local_addr().unwrap().port();
                    data_listener = Some(l);
                    stream
                        .write_all(
                            format!(
                                "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                port / 256,
                                port % 256
                            )
                            .as_bytes(),
                        )
                        .unwrap();
                } else if upper.starts_with("RETR ") {
                    stream.write_all(b"150 opening data\r\n").unwrap();
                    if let Some(l) = data_listener.take() {
                        let (mut data, _) = l.accept().unwrap();
                        data.write_all(&payload[offset..]).unwrap();
                    }
                    stream.write_all(b"226 transfer complete\r\n").unwrap();
                } else if upper.starts_with("QUIT") {
                    stream.write_all(b"221 bye\r\n").unwrap();
                    break;
                } else {
                    stream.write_all(b"500 unknown\r\n").unwrap();
                }
            }
        });
        let dir = temp_dir("resume-e2e");
        let part = dir.join("file.bin.part");
        fs::write(&part, &payload[..6]).unwrap();
        let meta = ResumeMeta {
            size: Some(payload.len() as u64),
            mtime: Some(1_704_164_645),
            ..Default::default()
        };
        resume_meta::save(&part, &meta);
        let uri = format!("ftp://127.0.0.1:{}/pub/file.bin", addr.port());
        let parsed = crate::engines::risuko::ftp::parse_ftp_uri(&uri).unwrap();
        let total = Arc::new(AtomicU64::new(0));
        let completed = Arc::new(AtomicU64::new(0));
        let out = run_ftp_ftps_download(
            &parsed,
            dir.to_str().unwrap(),
            "",
            &Map::new(),
            total.clone(),
            completed.clone(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU32::new(0)),
            CancelToken::new(),
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RisukoMutex::new(None)),
        )
        .unwrap();
        assert_eq!(out, dir.join("file.bin"));
        assert_eq!(fs::read(&out).unwrap(), payload);
        assert_eq!(completed.load(Ordering::Relaxed), payload.len() as u64);
        assert!(!resume_meta::path(&part).exists());
        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_ftp_stream_flushes_buffered_bytes_on_cancel() {
        let dir = temp_dir("copycancel");
        let part_path = dir.join("file.bin.part");
        let raw = File::create(&part_path).unwrap();
        let mut file = BufWriter::with_capacity(WRITE_BUF_SIZE, raw);
        let cancel = CancelToken::new();
        let mut reader = ChunkThenErrorReader {
            first: Some(b"partial before cancel".to_vec()),
            cancelled: Some(cancel.clone()),
        };
        let completed = AtomicU64::new(0);
        let speed = AtomicU64::new(0);
        let throttle = Throttle::new(
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RateLimiter::unlimited()),
        );
        let err = copy_ftp_stream_to_file(
            &mut reader,
            &mut file,
            0,
            &completed,
            &speed,
            &cancel,
            &throttle,
        )
        .unwrap_err();
        drop(file);
        assert_eq!(err, "FTP read error: interrupted");
        assert_eq!(completed.load(Ordering::Relaxed), 21);
        assert_eq!(fs::read(&part_path).unwrap(), b"partial before cancel");
        let _ = fs::remove_dir_all(&dir);
    }
}
