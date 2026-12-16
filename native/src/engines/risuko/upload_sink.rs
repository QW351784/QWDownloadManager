//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/upload/sink.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：`watch`/`CancellationToken` 改本地 `mirror` 等价类型；
//! `write_or_stall`/`run_with_stall` 改用 std::io::Write 与线程通道实现；异步 sink trait 形态保留待后续 WebDAV/S3 批次接入。

use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

use super::mirror::watch;
use super::mirror::CancelToken;

#[derive(Debug, Clone)]
pub struct UploadFile {
    pub local_path: PathBuf,
    pub remote_relative: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct UploadProgress {
    pub uploaded: u64,
    pub total: u64,
}

#[derive(Clone)]
pub struct UploadControl {
    pub cancel: CancelToken,
    pub progress: watch::Sender<UploadProgress>,
}

impl UploadControl {
    pub fn report(&self, uploaded: u64, total: u64) {
        let _ = self.progress.send(UploadProgress { uploaded, total });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadError {
    pub message: String,
    pub retryable: bool,
}

impl UploadError {
    pub fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }

    pub fn http(status: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: status == 408 || status == 429 || status >= 500,
        }
    }
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub(super) const UPLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(180);
pub(super) const UPLOAD_CLEANUP_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) fn stalled() -> String {
    format!(
        "upload stalled: no data moved for {}s",
        UPLOAD_STALL_TIMEOUT.as_secs()
    )
}

pub(super) fn ensure_local_readable(path: &Path) -> Result<(), UploadError> {
    std::fs::File::open(path)
        .map(drop)
        .map_err(|e| UploadError::fatal(format!("open {}: {e}", path.display())))
}

/// 阻塞版适配：写入采用 std::io::Write；写调用返回 `WouldBlock` 时按 `UPLOAD_STALL_TIMEOUT` 判定停滞。
/// 普通阻塞写调用本身无法被打断，超时依赖底层 socket 超时设置。
pub(super) fn write_or_stall<W>(
    writer: &mut W,
    data: &[u8],
    cancel: &CancelToken,
    label: &str,
) -> Result<(), UploadError>
where
    W: Write,
{
    let mut sent = 0;
    let mut stalled_since: Option<Instant> = None;
    while sent < data.len() {
        if cancel.is_cancelled() {
            return Err(UploadError::fatal("cancelled"));
        }
        match writer.write(&data[sent..]) {
            Ok(0) => {
                return Err(UploadError::transient(format!(
                    "{label} write: failed to write whole buffer"
                )))
            }
            Ok(n) => {
                sent += n;
                stalled_since = None;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let since = *stalled_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= UPLOAD_STALL_TIMEOUT {
                    return Err(UploadError::transient(stalled()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(UploadError::transient(format!("{label} write: {e}"))),
        }
    }
    writer
        .flush()
        .map_err(|e| UploadError::transient(format!("{label} write: {e}")))?;
    if cancel.is_cancelled() {
        return Err(UploadError::fatal("cancelled"));
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct Heartbeat {
    start: Instant,
    last_ms: AtomicU64,
}

impl Heartbeat {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            last_ms: AtomicU64::new(0),
        })
    }

    pub(super) fn touch(&self) {
        let ms = self.start.elapsed().as_millis() as u64;
        self.last_ms.store(ms, Ordering::Relaxed);
    }

    fn idle(&self) -> Duration {
        let now = self.start.elapsed().as_millis() as u64;
        Duration::from_millis(now.saturating_sub(self.last_ms.load(Ordering::Relaxed)))
    }
}

pub(super) fn run_with_stall<F, T>(
    work: F,
    hb: &Arc<Heartbeat>,
    stall: Duration,
) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    loop {
        let idle = hb.idle();
        if idle >= stall {
            return Err(format!(
                "upload stalled: no data moved for {}s",
                stall.as_secs()
            ));
        }
        let wait = (stall - idle).min(Duration::from_millis(50));
        match rx.recv_timeout(wait) {
            Ok(result) => {
                let _ = worker.join();
                return result;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                return Err("upload worker stopped unexpectedly".to_string());
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SinkConfig {
    Webdav(WebdavConfig),
    S3(S3Config),
    Sftp(SftpConfig),
    Ftp(FtpConfig),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WebdavConfig {
    pub endpoint: String,
    #[serde(default)]
    pub base_path: String,
    #[serde(default)]
    pub username: String,
    #[serde(default, skip_serializing)]
    pub password: String,
    #[serde(default)]
    pub insecure: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct S3Config {
    pub endpoint: String,
    #[serde(default)]
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    #[serde(default, skip_serializing)]
    pub secret_access_key: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub force_path_style: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SftpConfig {
    pub host: String,
    #[serde(default = "default_sftp_port")]
    pub port: u16,
    pub username: String,
    #[serde(default, skip_serializing)]
    pub password: String,
    #[serde(default, skip_serializing)]
    pub private_key: String,
    #[serde(default)]
    pub base_path: String,
}

fn default_sftp_port() -> u16 {
    22
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FtpConfig {
    pub host: String,
    #[serde(default = "default_ftp_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default, skip_serializing)]
    pub password: String,
    #[serde(default)]
    pub base_path: String,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub insecure: bool,
}

fn default_ftp_port() -> u16 {
    21
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[derive(Default)]
pub enum PostUploadAction {
    #[default]
    Keep,
    Trash,
    Move,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadSinkRecord {
    pub id: String,
    pub label: String,
    pub config: SinkConfig,
    #[serde(default)]
    pub post_action: PostUploadAction,
    #[serde(default)]
    pub move_target: Option<PathBuf>,
    pub created_at: u64,
    #[serde(default)]
    pub last_used_at: Option<u64>,
}

pub type UploadFuture<'a> = Pin<Box<dyn Future<Output = Result<String, UploadError>> + Send + 'a>>;
pub type TestFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

pub trait UploadSink: Send + Sync {
    fn upload<'a>(&'a self, file: &'a UploadFile, ctl: &'a UploadControl) -> UploadFuture<'a>;

    fn test<'a>(&'a self) -> TestFuture<'a>;
}

pub type BoxedSink = Arc<dyn UploadSink>;

pub fn validate_remote_relative(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("Remote upload path is empty".to_string());
    }
    if raw.chars().any(|c| c.is_control() || c == '\\') {
        return Err(format!("Unsafe characters in remote path: '{raw}'"));
    }
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(format!(
                "Path traversal not allowed in remote path: '{raw}'"
            ));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err("Remote upload path is empty".to_string());
    }
    Ok(parts.join("/"))
}

pub fn validate_remote_base_path(raw: &str) -> Result<(), String> {
    if raw.chars().any(|c| c.is_control() || c == '\\') {
        return Err(format!("Unsafe characters in remote base path: '{raw}'"));
    }
    if raw.split('/').any(|seg| seg == "..") {
        return Err(format!(
            "Path traversal not allowed in remote base path: '{raw}'"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tempdir() -> std::io::Result<TempDir> {
        let path = std::env::temp_dir().join(format!(
            "risuko-upload-sink-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path)?;
        Ok(TempDir(path))
    }

    #[test]
    fn webdav_config_round_trip_camel_case() {
        let cfg = SinkConfig::Webdav(WebdavConfig {
            endpoint: "https://dav.example.com".into(),
            base_path: "uploads".into(),
            username: "u".into(),
            password: String::new(),
            insecure: true,
        });
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"kind\":\"webdav\""));
        assert!(json.contains("\"basePath\":\"uploads\""));
        let back: SinkConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn s3_config_serializes_camel_case() {
        let cfg = SinkConfig::S3(S3Config {
            endpoint: "https://s3.amazonaws.com".into(),
            region: "us-west-2".into(),
            bucket: "mybucket".into(),
            access_key_id: "AKIA".into(),
            secret_access_key: String::new(),
            prefix: "folder".into(),
            force_path_style: true,
        });
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"kind\":\"s3\""));
        assert!(json.contains("\"accessKeyId\":\"AKIA\""));
        assert!(json.contains("\"forcePathStyle\":true"));
        let back: SinkConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn sftp_default_port_22() {
        let json = r#"{"kind":"sftp","host":"h","username":"u"}"#;
        let cfg: SinkConfig = serde_json::from_str(json).unwrap();
        match cfg {
            SinkConfig::Sftp(c) => {
                assert_eq!(c.port, 22);
                assert_eq!(c.password, "");
                assert_eq!(c.private_key, "");
                assert_eq!(c.base_path, "");
            }
            _ => panic!("expected sftp"),
        }
    }

    #[test]
    fn ftp_default_port_21() {
        let json = r#"{"kind":"ftp","host":"h"}"#;
        let cfg: SinkConfig = serde_json::from_str(json).unwrap();
        match cfg {
            SinkConfig::Ftp(c) => {
                assert_eq!(c.port, 21);
                assert!(!c.secure);
                assert_eq!(c.username, "");
            }
            _ => panic!("expected ftp"),
        }
    }

    #[test]
    fn post_action_serde_kebab_case() {
        assert_eq!(
            serde_json::to_string(&PostUploadAction::Keep).unwrap(),
            "\"keep\""
        );
        assert_eq!(
            serde_json::to_string(&PostUploadAction::Trash).unwrap(),
            "\"trash\""
        );
        assert_eq!(
            serde_json::to_string(&PostUploadAction::Move).unwrap(),
            "\"move\""
        );
        assert_eq!(PostUploadAction::default(), PostUploadAction::Keep);
    }

    #[test]
    fn upload_sink_record_round_trip() {
        let rec = UploadSinkRecord {
            id: "id-1".into(),
            label: "My Sink".into(),
            config: SinkConfig::Webdav(WebdavConfig {
                endpoint: "https://e".into(),
                base_path: String::new(),
                username: String::new(),
                password: String::new(),
                insecure: false,
            }),
            post_action: PostUploadAction::Trash,
            move_target: None,
            created_at: 1_700_000_000,
            last_used_at: Some(1_700_000_100),
        };
        let json = serde_json::to_string(&rec).unwrap();
        assert!(json.contains("\"postAction\":\"trash\""));
        assert!(json.contains("\"createdAt\":1700000000"));
        let back: UploadSinkRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, rec.id);
        assert_eq!(back.post_action, rec.post_action);
    }

    #[test]
    fn upload_control_report_propagates() {
        let tx = watch::Sender::new(UploadProgress {
            uploaded: 0,
            total: 0,
        });
        let rx = tx.subscribe();
        let ctl = UploadControl {
            cancel: CancelToken::new(),
            progress: tx,
        };
        ctl.report(50, 100);
        let snap = rx.borrow();
        assert_eq!(snap.uploaded, 50);
        assert_eq!(snap.total, 100);
    }

    #[test]
    fn run_with_stall_fails_when_idle() {
        let hb = Heartbeat::new();
        let r: Result<(), String> = run_with_stall(
            || {
                std::thread::sleep(Duration::from_millis(300));
                Ok(())
            },
            &hb,
            Duration::from_millis(50),
        );
        assert!(r.unwrap_err().contains("stalled"));
    }

    struct WouldBlockWriter;
    impl std::io::Write for WouldBlockWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_or_stall_obeys_cancel() {
        let mut writer = WouldBlockWriter;
        let cancel = CancelToken::new();
        cancel.cancel();
        let cancelled = write_or_stall(&mut writer, &[0u8; 64], &cancel, "TEST");
        assert_eq!(cancelled.unwrap_err().message, "cancelled");
    }

    #[test]
    fn write_or_stall_writes_all_bytes() {
        let mut sink = Vec::new();
        let cancel = CancelToken::new();
        let data: Vec<u8> = (0..64).collect();
        write_or_stall(&mut sink, &data, &cancel, "TEST").unwrap();
        assert_eq!(sink, data);
    }

    #[test]
    fn run_with_stall_returns_finished_work() {
        let hb = Heartbeat::new();
        let hb2 = hb.clone();
        let r = run_with_stall(
            move || {
                hb2.touch();
                Ok::<_, String>(7)
            },
            &hb,
            Duration::from_secs(10),
        );
        assert_eq!(r.unwrap(), 7);
    }

    #[test]
    fn http_errors_retry_only_on_timeouts_throttling_and_server_faults() {
        for status in [503, 429, 408] {
            assert!(UploadError::http(status, "x").retryable, "{status}");
        }
        for status in [403, 401, 404, 400] {
            assert!(!UploadError::http(status, "x").retryable, "{status}");
        }
    }

    #[test]
    fn transient_and_fatal_errors_are_explicit() {
        assert!(UploadError::transient("x").retryable);
        assert!(!UploadError::fatal("x").retryable);
        assert_eq!(UploadError::fatal("boom").to_string(), "boom");
    }

    #[test]
    fn a_missing_or_unreadable_local_file_is_fatal() {
        let dir = tempdir().unwrap();
        let err = ensure_local_readable(&dir.path().join("gone.bin")).unwrap_err();
        assert!(!err.retryable);
        assert!(err.message.starts_with("open "));
        let present = dir.path().join("here.bin");
        std::fs::write(&present, b"x").unwrap();
        ensure_local_readable(&present).unwrap();
    }

    #[test]
    fn file_name_words_do_not_make_a_server_fault_permanent() {
        let e = UploadError::http(
            503,
            "S3 PUT https://h/b/IMG_4031-oauth-login.jpg returned 503 Service Unavailable: busy",
        );
        assert!(e.retryable);
    }

    #[test]
    fn validate_remote_relative_preserves_spaces_and_rejects_traversal_or_controls() {
        assert_eq!(
            validate_remote_relative(" leading.txt").unwrap(),
            " leading.txt"
        );
        assert_eq!(
            validate_remote_relative("trailing.txt ").unwrap(),
            "trailing.txt "
        );
        assert_eq!(
            validate_remote_relative("/dir// sub/file.bin ").unwrap(),
            "dir/ sub/file.bin "
        );
        for bad in [
            "", "/", "///", "../evil", "a/../b", "./a", "a/./b", "a\\b", "a\nb", "a\r", "a\0b",
        ] {
            assert!(validate_remote_relative(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn validate_remote_base_path_allows_normal_paths_and_rejects_traversal_or_controls() {
        for ok in ["", "/", "/uploads/2026", "uploads/ sub "] {
            assert!(validate_remote_base_path(ok).is_ok(), "{ok:?}");
        }
        for bad in ["..", "../uploads", "/a/../b", "a\\b", "a\nb", "a\0b"] {
            assert!(validate_remote_base_path(bad).is_err(), "{bad:?}");
        }
    }
}
