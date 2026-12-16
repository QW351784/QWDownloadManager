//! 逐行移植自 Risuko `crates/risuko-engine/src/engine/upload/sftp.rs`
//! （commit 5e2c66c，MIT）。
//!
//! 阻塞版适配：russh 仍为异步 API，因此由独立线程持有当前线程 tokio 运行时完成
//! SSH 连接、认证与 subsystem 通道，再通过 `bridge` 把 `ChannelStream` 接到本地同步
//! `RawSftpSession`。上游 `FuturesUnordered` 写并发在本项目同步会话上按块顺序发送
//! （本地 SFTP 会话本身串行处理请求），字节布局、续写偏移、清理与错误重试语义一致。

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use russh::client;
use tokio::io::AsyncReadExt;

use super::sftp_wire::{Limits, OpenFlags, RawSftpSession, SftpError, StatusCode, LIMITS_EXT};
use super::ssh_auth::authenticate;
use super::ssh_known_hosts::TofuHandler;
use super::upload_sink::{
    stalled, validate_remote_base_path, validate_remote_relative, SftpConfig, UploadControl,
    UploadError, UploadFile, UploadSink, UPLOAD_CLEANUP_TIMEOUT, UPLOAD_STALL_TIMEOUT,
};

const DEFAULT_WRITE_LEN: usize = 32 * 1024;
const MAX_WRITE_LEN: usize = 256 * 1024;
// SSH_FXP_WRITE framing excluding handle bytes:
// packet_len(4) + type(1) + id(4) + handle_len(4) + offset(8) + data_len(4)
const WRITE_PACKET_OVERHEAD: usize = 25;
const SFTP_MAX_WRITE_AHEAD: usize = 64;
const SFTP_MAX_IN_FLIGHT_BYTES: usize = 4 * 1024 * 1024;
const SFTP_REQUEST_TIMEOUT: Duration = UPLOAD_STALL_TIMEOUT;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

fn write_ahead_limit(max_write_len: usize) -> usize {
    let by_bytes = SFTP_MAX_IN_FLIGHT_BYTES
        .checked_div(max_write_len)
        .unwrap_or(SFTP_MAX_WRITE_AHEAD);
    by_bytes.clamp(1, SFTP_MAX_WRITE_AHEAD)
}

fn max_write_len_for_handle(limits: Limits, handle_len: usize) -> Result<usize, UploadError> {
    let mut max_write_len = match limits.write_len.filter(|&limit| limit > 0) {
        Some(limit) => limit.min(MAX_WRITE_LEN as u64) as usize,
        None => DEFAULT_WRITE_LEN,
    };
    if let Some(max_packet_len) = limits.packet_len.filter(|&limit| limit > 0) {
        let framing = (WRITE_PACKET_OVERHEAD as u64).saturating_add(handle_len as u64);
        let payload_budget = max_packet_len.saturating_sub(framing);
        if payload_budget == 0 {
            return Err(UploadError::fatal(format!(
                "SFTP server max packet length ({max_packet_len}) is too small for a write packet ({framing} bytes of framing)"
            )));
        }
        max_write_len = max_write_len.min(payload_budget.min(MAX_WRITE_LEN as u64) as usize);
    }
    Ok(max_write_len)
}

fn sftp_error(context: &str, error: &SftpError) -> UploadError {
    let message = format!("{context}: {error}");
    let refused = match error {
        SftpError::Status(status) => !matches!(
            status.status_code,
            StatusCode::NoConnection | StatusCode::ConnectionLost
        ),
        SftpError::Limited(_) => true,
        SftpError::Io(_)
        | SftpError::Timeout
        | SftpError::UnexpectedPacket
        | SftpError::UnexpectedBehavior(_) => false,
    };
    if refused {
        UploadError::fatal(message)
    } else {
        UploadError::transient(message)
    }
}

/// 同步 `Read + Write` 的 SSH subsystem 字节流桥。
struct BridgeStream {
    write_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    read_rx: mpsc::Receiver<Vec<u8>>,
    read_buf: Vec<u8>,
    read_pos: usize,
}

impl Read for BridgeStream {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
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
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        self.write_tx.send(data.to_vec()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "SSH channel closed")
        })?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct BridgeParts {
    write_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    read_rx: mpsc::Receiver<Vec<u8>>,
    stop_tx: tokio::sync::watch::Sender<bool>,
}

/// 持有 SSH 后台线程；drop 时通知桥接任务退出并 join 线程。
struct SftpConnection {
    stop_tx: Option<tokio::sync::watch::Sender<bool>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for SftpConnection {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_ssh_thread(cfg: SftpConfig, ready_tx: mpsc::SyncSender<Result<BridgeParts, UploadError>>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready_tx.send(Err(UploadError::transient(format!(
                "SSH runtime init failed: {e}"
            ))));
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
        let addr = super::ftp_download::host_port(&cfg.host, cfg.port);
        let handler = TofuHandler::new(addr.clone());
        let mut session = match client::connect(config, &addr, handler).await {
            Ok(session) => session,
            Err(e) => {
                let message = format!("SSH connect failed: {e}");
                let err = if matches!(e, russh::Error::UnknownKey) {
                    UploadError::fatal(message)
                } else {
                    UploadError::transient(message)
                };
                let _ = ready_tx.send(Err(err));
                return;
            }
        };

        let key = if cfg.private_key.is_empty() {
            None
        } else {
            match russh::keys::decode_secret_key(&cfg.private_key, None) {
                Ok(key) => Some(key),
                Err(e) => {
                    eprintln!("SFTP key decode error: {e}");
                    None
                }
            }
        };
        let password = (!cfg.password.is_empty()).then_some(cfg.password.as_str());
        match authenticate(&mut session, &cfg.username, key, password).await {
            Ok(true) => {}
            Ok(false) => {
                let _ = ready_tx.send(Err(UploadError::fatal("SFTP authentication failed")));
                return;
            }
            Err(e) => {
                let _ = ready_tx.send(Err(UploadError::transient(e)));
                return;
            }
        }

        let channel = match session.channel_open_session().await {
            Ok(channel) => channel,
            Err(e) => {
                let _ = ready_tx.send(Err(UploadError::transient(format!(
                    "SSH channel open failed: {e}"
                ))));
                return;
            }
        };
        if let Err(e) = channel.request_subsystem(true, "sftp").await {
            let _ = ready_tx.send(Err(UploadError::transient(format!(
                "SFTP subsystem request failed: {e}"
            ))));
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

pub struct SftpSink {
    cfg: SftpConfig,
}

impl SftpSink {
    pub fn new(cfg: SftpConfig) -> Result<Self, String> {
        if cfg.host.trim().is_empty() {
            return Err("SFTP host is empty".into());
        }
        if cfg.username.trim().is_empty() {
            return Err("SFTP username is empty".into());
        }
        if cfg.password.is_empty() && cfg.private_key.is_empty() {
            return Err("SFTP requires a password or a private key".into());
        }
        validate_remote_base_path(&cfg.base_path)?;
        Ok(Self { cfg })
    }

    fn connect(&self) -> Result<(SftpConnection, RawSftpSession, Limits), UploadError> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let cfg = self.cfg.clone();
        let thread = std::thread::Builder::new()
            .name("risuko-sftp-ssh".into())
            .spawn(move || run_ssh_thread(cfg, ready_tx))
            .map_err(|e| UploadError::transient(format!("SSH thread spawn failed: {e}")))?;

        let parts = match ready_rx.recv_timeout(CONNECT_TIMEOUT) {
            Ok(Ok(parts)) => parts,
            Ok(Err(e)) => return Err(e),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(UploadError::transient("SFTP connect timed out"));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(UploadError::transient("SSH connect thread terminated"));
            }
        };
        let connection = SftpConnection {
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
        sftp.set_timeout(SFTP_REQUEST_TIMEOUT.as_secs());
        let version = sftp
            .init()
            .map_err(|e| sftp_error("SFTP session init failed", &e))?;
        let mut limits = Limits::default();
        if version.extensions.get(LIMITS_EXT).is_some_and(|v| v == "1") {
            match sftp.limits() {
                Ok(ext) => {
                    limits = ext.into();
                    sftp.set_limits(limits);
                }
                Err(e) => eprintln!("SFTP limits extension failed: {e}"),
            }
        }
        Ok((connection, sftp, limits))
    }

    fn ensure_parent_dirs(&self, sftp: &RawSftpSession, full_path: &str) -> Result<(), String> {
        let parent = match full_path.rsplit_once('/') {
            Some((p, _)) if !p.is_empty() => p.to_string(),
            _ => return Ok(()),
        };

        let absolute = parent.starts_with('/');
        let mut accum = String::new();
        if absolute {
            accum.push('/');
        }
        for seg in parent.split('/').filter(|s| !s.is_empty()) {
            if !accum.is_empty() && !accum.ends_with('/') {
                accum.push('/');
            }
            accum.push_str(seg);
            if sftp.stat(&accum).is_ok() {
                continue;
            }
            if let Err(e) = sftp.mkdir(&accum) {
                eprintln!("SFTP mkdir {accum} ignored: {e}");
            }
        }
        Ok(())
    }

    fn full_remote_path(&self, remote_relative: &str) -> String {
        let rel = remote_relative.trim_start_matches('/');
        if self.cfg.base_path == "/" {
            return format!("/{rel}");
        }
        let base = self.cfg.base_path.trim_end_matches('/');
        if base.is_empty() {
            rel.to_string()
        } else {
            format!("{base}/{rel}")
        }
    }
}

fn discard_partial(handle: &[u8], sftp: &RawSftpSession, remote_tmp: &str) {
    sftp.set_timeout(UPLOAD_CLEANUP_TIMEOUT.as_secs());
    let _ = sftp.close(handle);
    if let Err(e) = sftp.remove(remote_tmp) {
        eprintln!("SFTP cleanup of partial {remote_tmp} ignored: {e}");
    }
    sftp.set_timeout(SFTP_REQUEST_TIMEOUT.as_secs());
}

impl UploadSink for SftpSink {
    fn upload(&self, file: &UploadFile, ctl: &UploadControl) -> Result<String, UploadError> {
        if ctl.cancel.is_cancelled() {
            return Err(UploadError::fatal("cancelled"));
        }
        let safe_rel =
            validate_remote_relative(&file.remote_relative).map_err(UploadError::fatal)?;

        let (_connection, sftp, limits) = self.connect().inspect_err(|e| {
            eprintln!("SFTP connect failed: {e}");
        })?;
        let remote = self.full_remote_path(&safe_rel);
        eprintln!("SFTP upload starting: remote={remote}");
        self.ensure_parent_dirs(&sftp, &remote)
            .inspect_err(|e| eprintln!("SFTP ensure_parent_dirs({remote}) failed: {e}"))
            .map_err(UploadError::fatal)?;

        let remote_tmp = format!("{remote}.part");
        let handle: Arc<[u8]> = sftp
            .open(
                &remote_tmp,
                OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::TRUNCATE,
            )
            .map_err(|e| {
                eprintln!("SFTP open {remote_tmp}: {e}");
                eprintln!("SFTP open failed: {e}");
                sftp_error("SFTP open failed", &e)
            })?
            .handle
            .into();

        let max_write_len = match max_write_len_for_handle(limits, handle.len()) {
            Ok(len) => len,
            Err(e) => {
                discard_partial(&handle, &sftp, &remote_tmp);
                return Err(e);
            }
        };
        let _write_ahead = write_ahead_limit(max_write_len);

        let local: PathBuf = file.local_path.clone();
        let mut local_file = match std::fs::File::open(&local) {
            Ok(file) => file,
            Err(e) => {
                discard_partial(&handle, &sftp, &remote_tmp);
                return Err(UploadError::fatal(format!("open {}: {e}", local.display())));
            }
        };

        let mut offset: u64 = 0;
        let mut sent: u64 = 0;
        loop {
            if ctl.cancel.is_cancelled() {
                discard_partial(&handle, &sftp, &remote_tmp);
                return Err(UploadError::fatal("cancelled"));
            }
            let mut chunk = vec![0u8; max_write_len];
            let mut filled = 0;
            while filled < max_write_len {
                match local_file.read(&mut chunk[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) => {
                        discard_partial(&handle, &sftp, &remote_tmp);
                        return Err(UploadError::fatal(format!("local read: {e}")));
                    }
                }
            }
            if filled == 0 {
                break;
            }
            chunk.truncate(filled);
            let chunk_len = filled as u64;
            if let Err(e) = sftp.write(&handle, offset, &chunk) {
                discard_partial(&handle, &sftp, &remote_tmp);
                return Err(sftp_error("SFTP write", &e));
            }
            if ctl.cancel.is_cancelled() {
                discard_partial(&handle, &sftp, &remote_tmp);
                return Err(UploadError::fatal("cancelled"));
            }
            offset += chunk_len;
            sent += chunk_len;
            ctl.report(sent, file.size.max(sent));
        }

        if let Err(e) = sftp.close(&handle) {
            if let Err(re) = sftp.remove(&remote_tmp) {
                eprintln!("SFTP cleanup after close failure ignored: {re}");
            }
            return Err(sftp_error("SFTP close", &e));
        }

        // Some servers' SFTPv3 `rename` fails if the destination exists
        if let Err(e) = sftp.rename(&remote_tmp, &remote) {
            eprintln!("SFTP rename {remote_tmp} -> {remote} failed ({e}); retrying after unlink");
            let _ = sftp.remove(&remote);
            if let Err(e2) = sftp.rename(&remote_tmp, &remote) {
                let _ = sftp.remove(&remote_tmp);
                return Err(sftp_error(
                    &format!("SFTP rename {remote_tmp} -> {remote}"),
                    &e2,
                ));
            }
        }

        ctl.report(file.size, file.size);
        let remote_for_url = remote.trim_start_matches('/');
        Ok(format!(
            "sftp://{}@{}:{}/{}",
            self.cfg.username, self.cfg.host, self.cfg.port, remote_for_url
        ))
    }

    fn test(&self) -> Result<(), String> {
        let (_connection, sftp, _) = self.connect().map_err(|e| e.message)?;
        let probe = if self.cfg.base_path.trim().is_empty() {
            "/".to_string()
        } else {
            self.cfg.base_path.clone()
        };
        match sftp.stat(&probe) {
            Ok(_) => Ok(()),
            Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                Ok(())
            }
            Err(e) => Err(format!("stat {probe}: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(host: &str, user: &str, pass: &str, key: &str, base: &str) -> SftpConfig {
        SftpConfig {
            host: host.into(),
            port: 22,
            username: user.into(),
            password: pass.into(),
            private_key: key.into(),
            base_path: base.into(),
        }
    }

    fn status(code: StatusCode) -> SftpError {
        SftpError::Status(super::super::sftp_wire::Status {
            status_code: code,
            error_message: "server said".into(),
        })
    }

    #[test]
    fn server_refusals_are_fatal_and_dropped_connections_retry() {
        for code in [
            StatusCode::PermissionDenied,
            StatusCode::NoSuchFile,
            StatusCode::OpUnsupported,
            StatusCode::Failure,
        ] {
            assert!(!sftp_error("x", &status(code)).retryable, "{code:?}");
        }
        for code in [StatusCode::ConnectionLost, StatusCode::NoConnection] {
            assert!(sftp_error("x", &status(code)).retryable, "{code:?}");
        }
        for dropped in [
            SftpError::Timeout,
            SftpError::Io("reset".into()),
            SftpError::UnexpectedBehavior("session closed".into()),
            SftpError::UnexpectedBehavior("sender dropped".into()),
            SftpError::UnexpectedPacket,
        ] {
            assert!(sftp_error("x", &dropped).retryable, "{dropped:?}");
        }
        assert!(!sftp_error("x", &SftpError::Limited("too big".into())).retryable);
    }

    #[test]
    fn rejects_empty_host() {
        assert!(SftpSink::new(cfg("", "u", "p", "", "")).is_err());
        assert!(SftpSink::new(cfg("   ", "u", "p", "", "")).is_err());
    }

    #[test]
    fn rejects_empty_username() {
        assert!(SftpSink::new(cfg("h", "", "p", "", "")).is_err());
    }

    #[test]
    fn rejects_no_credentials() {
        assert!(SftpSink::new(cfg("h", "u", "", "", "")).is_err());
    }

    #[test]
    fn accepts_password_only() {
        assert!(SftpSink::new(cfg("h", "u", "secret", "", "")).is_ok());
    }

    #[test]
    fn accepts_private_key_only() {
        assert!(SftpSink::new(cfg("h", "u", "", "PEM-DATA", "")).is_ok());
    }

    #[test]
    fn full_remote_no_base() {
        let s = SftpSink::new(cfg("h", "u", "p", "", "")).unwrap();
        assert_eq!(s.full_remote_path("foo/bar.bin"), "foo/bar.bin");
        assert_eq!(s.full_remote_path("/foo/bar.bin"), "foo/bar.bin");
    }

    #[test]
    fn full_remote_with_base() {
        let s = SftpSink::new(cfg("h", "u", "p", "", "/data/uploads")).unwrap();
        assert_eq!(
            s.full_remote_path("foo/bar.bin"),
            "/data/uploads/foo/bar.bin"
        );
    }

    #[test]
    fn full_remote_strips_trailing_base_slash() {
        let s = SftpSink::new(cfg("h", "u", "p", "", "/data/")).unwrap();
        assert_eq!(s.full_remote_path("file.bin"), "/data/file.bin");
    }

    #[test]
    fn full_remote_strips_leading_relative_slash() {
        let s = SftpSink::new(cfg("h", "u", "p", "", "/data")).unwrap();
        assert_eq!(s.full_remote_path("/file.bin"), "/data/file.bin");
    }

    #[test]
    fn max_write_len_respects_small_server_limit_and_caps_large_limit() {
        assert_eq!(
            max_write_len_for_handle(Limits::default(), 4).unwrap(),
            DEFAULT_WRITE_LEN
        );
        assert_eq!(
            max_write_len_for_handle(
                Limits {
                    write_len: Some(4096),
                    ..Default::default()
                },
                4,
            )
            .unwrap(),
            4096
        );
        assert_eq!(
            max_write_len_for_handle(
                Limits {
                    write_len: Some(1),
                    ..Default::default()
                },
                4,
            )
            .unwrap(),
            1
        );
        assert_eq!(
            max_write_len_for_handle(
                Limits {
                    write_len: Some(1024 * 1024),
                    ..Default::default()
                },
                4,
            )
            .unwrap(),
            MAX_WRITE_LEN
        );
    }

    #[test]
    fn max_write_len_accounts_for_actual_handle_framing_and_matches_wire_packet() {
        let handle = "h".repeat(256);
        let packet_len = 32 * 1024;
        let limits = Limits {
            packet_len: Some(packet_len as u64),
            write_len: Some(MAX_WRITE_LEN as u64),
            ..Default::default()
        };
        let chunk_len = max_write_len_for_handle(limits, handle.len()).unwrap();
        assert_eq!(chunk_len, packet_len - WRITE_PACKET_OVERHEAD - handle.len());

        let encoded = super::super::sftp_wire::encode_write_packet(
            1,
            handle.as_bytes(),
            0,
            &vec![0u8; chunk_len],
        );
        assert_eq!(encoded.len(), packet_len);

        let small = max_write_len_for_handle(
            Limits {
                packet_len: Some(200),
                ..Default::default()
            },
            4,
        )
        .unwrap();
        assert_eq!(small, 200 - WRITE_PACKET_OVERHEAD - 4);
    }

    #[test]
    fn max_write_len_rejects_packet_limit_too_small_for_framing() {
        let exact_framing = (WRITE_PACKET_OVERHEAD + 8) as u64;
        let err = max_write_len_for_handle(
            Limits {
                packet_len: Some(exact_framing),
                ..Default::default()
            },
            8,
        )
        .unwrap_err();
        assert!(!err.retryable);

        let tiny = max_write_len_for_handle(
            Limits {
                packet_len: Some(10),
                ..Default::default()
            },
            4,
        )
        .unwrap_err();
        assert!(!tiny.retryable);

        assert_eq!(
            max_write_len_for_handle(
                Limits {
                    packet_len: Some(exact_framing + 1),
                    ..Default::default()
                },
                8,
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn write_ahead_limit_bounds_in_flight_bytes_and_request_count() {
        assert_eq!(write_ahead_limit(MAX_WRITE_LEN), 16);
        assert_eq!(write_ahead_limit(128 * 1024), 32);
        assert_eq!(write_ahead_limit(64 * 1024), SFTP_MAX_WRITE_AHEAD);
        assert_eq!(write_ahead_limit(DEFAULT_WRITE_LEN), SFTP_MAX_WRITE_AHEAD);
        assert_eq!(write_ahead_limit(1), SFTP_MAX_WRITE_AHEAD);
        assert_eq!(write_ahead_limit(0), SFTP_MAX_WRITE_AHEAD);
        assert_eq!(write_ahead_limit(SFTP_MAX_IN_FLIGHT_BYTES + 1), 1);
        for chunk_len in [
            1,
            4096,
            DEFAULT_WRITE_LEN,
            64 * 1024,
            128 * 1024,
            MAX_WRITE_LEN,
        ] {
            let ahead = write_ahead_limit(chunk_len);
            assert!((1..=SFTP_MAX_WRITE_AHEAD).contains(&ahead));
            assert!(ahead * chunk_len <= SFTP_MAX_IN_FLIGHT_BYTES);
        }
    }
}
