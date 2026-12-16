//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/ftp/mod.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 已落 URI 判定/解析、已粘贴私钥判定、`run_ftp_download` 统一入口与 `initial_part_path`；FTP/FTPS 走 `ftp_download`，SFTP 走 `sftp_download`。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64};
use std::sync::Arc;

use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpProtocol {
    Ftp,
    Ftps,
    Sftp,
}

#[derive(Debug, Clone)]
pub struct FtpUri {
    pub protocol: FtpProtocol,
    pub user: Option<String>,
    pub password: Option<String>,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub(crate) fn is_pasted_private_key(source: &str) -> bool {
    source.contains("----BEGIN")
}

pub fn is_ftp_uri(uri: &str) -> bool {
    detect_ftp_protocol(uri).is_some()
}

pub fn detect_ftp_protocol(uri: &str) -> Option<FtpProtocol> {
    let lower = uri.trim().to_lowercase();
    if lower.starts_with("sftp://") {
        Some(FtpProtocol::Sftp)
    } else if lower.starts_with("ftps://") {
        Some(FtpProtocol::Ftps)
    } else if lower.starts_with("ftp://") {
        Some(FtpProtocol::Ftp)
    } else {
        None
    }
}

pub fn parse_ftp_uri(uri: &str) -> Result<FtpUri, String> {
    let protocol = detect_ftp_protocol(uri).ok_or("Not an FTP/FTPS/SFTP URI")?;

    let default_port = match protocol {
        FtpProtocol::Ftp => 21,
        FtpProtocol::Ftps => 990,
        FtpProtocol::Sftp => 22,
    };

    let parsed = reqwest::Url::parse(uri.trim()).map_err(|e| format!("Invalid URI: {e}"))?;

    let decode = |s: &str| -> Result<String, String> {
        percent_encoding::percent_decode_str(s)
            .decode_utf8()
            .map(|c| c.into_owned())
            .map_err(|e| e.to_string())
    };

    let host = match parsed.host_str() {
        Some(h) if !h.is_empty() => h.trim_start_matches('[').trim_end_matches(']').to_string(),
        _ => return Err("Empty host in URI".to_string()),
    };

    let user = match parsed.username() {
        "" => None,
        u => Some(decode(u)?),
    };
    let password = parsed.password().map(decode).transpose()?;

    let path = decode(parsed.path())?;

    Ok(FtpUri {
        protocol,
        user,
        password,
        host,
        port: parsed.port().unwrap_or(default_port),
        path: if path.is_empty() {
            "/".to_string()
        } else {
            path
        },
    })
}

#[allow(dead_code)]
pub(crate) fn initial_part_path_uri(uri: &str) -> Option<PathBuf> {
    parse_ftp_uri(uri).ok().map(|p| PathBuf::from(p.path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_ftp_protocol() {
        assert_eq!(
            detect_ftp_protocol("ftp://host/file"),
            Some(FtpProtocol::Ftp)
        );
        assert_eq!(
            detect_ftp_protocol("ftps://host/file"),
            Some(FtpProtocol::Ftps)
        );
        assert_eq!(
            detect_ftp_protocol("sftp://host/file"),
            Some(FtpProtocol::Sftp)
        );
        assert_eq!(detect_ftp_protocol("http://host/file"), None);
        assert_eq!(
            detect_ftp_protocol("FTP://HOST/file"),
            Some(FtpProtocol::Ftp)
        );
    }

    #[test]
    fn test_parse_ftp_uri_simple() {
        let uri = parse_ftp_uri("ftp://example.com/pub/file.zip").unwrap();
        assert_eq!(uri.protocol, FtpProtocol::Ftp);
        assert_eq!(uri.host, "example.com");
        assert_eq!(uri.port, 21);
        assert_eq!(uri.path, "/pub/file.zip");
        assert!(uri.user.is_none());
        assert!(uri.password.is_none());
    }

    #[test]
    fn test_parse_ftp_uri_with_credentials() {
        let uri = parse_ftp_uri("ftp://user:p%40ss@host:2121/dir/file.zip").unwrap();
        assert_eq!(uri.user.as_deref(), Some("user"));
        assert_eq!(uri.password.as_deref(), Some("p@ss"));
        assert_eq!(uri.host, "host");
        assert_eq!(uri.port, 2121);
        assert_eq!(uri.path, "/dir/file.zip");
    }

    #[test]
    fn test_parse_sftp_uri() {
        let uri = parse_ftp_uri("sftp://myuser@server.com/home/file.tar.gz").unwrap();
        assert_eq!(uri.protocol, FtpProtocol::Sftp);
        assert_eq!(uri.user.as_deref(), Some("myuser"));
        assert!(uri.password.is_none());
        assert_eq!(uri.host, "server.com");
        assert_eq!(uri.port, 22);
        assert_eq!(uri.path, "/home/file.tar.gz");
    }

    #[test]
    fn test_parse_ftps_uri() {
        let uri = parse_ftp_uri("ftps://host:990/file.bin").unwrap();
        assert_eq!(uri.protocol, FtpProtocol::Ftps);
        assert_eq!(uri.port, 990);
    }

    #[test]
    fn test_is_ftp_uri() {
        assert!(is_ftp_uri("ftp://host/file"));
        assert!(is_ftp_uri("ftps://host/file"));
        assert!(is_ftp_uri("sftp://host/file"));
        assert!(!is_ftp_uri("http://host/file"));
        assert!(!is_ftp_uri("magnet:?xt=urn:btih:abc"));
    }

    #[test]
    fn pasted_private_key_detects_pem_begin() {
        assert!(is_pasted_private_key("----BEGIN OPENSSH PRIVATE KEY"));
        assert!(!is_pasted_private_key("plain/path/key.pem"));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_ftp_download(
    uri: &str,
    dir: &str,
    out: &str,
    options: &Map<String, Value>,
    total: Arc<AtomicU64>,
    completed: Arc<AtomicU64>,
    speed: Arc<AtomicU64>,
    connections: Arc<AtomicU32>,
    cancel_token: super::mirror::CancelToken,
    global_limiter: Arc<super::limits::RateLimiter>,
    task_limiter: Arc<super::limits::RateLimiter>,
    adopted_filename: Arc<super::mirror::Mutex<Option<String>>>,
) -> Result<PathBuf, String> {
    let parsed = parse_ftp_uri(uri)?;
    match parsed.protocol {
        FtpProtocol::Ftp | FtpProtocol::Ftps => super::ftp_download::run_ftp_ftps_download(
            &parsed,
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
            adopted_filename,
        ),
        FtpProtocol::Sftp => super::sftp_download::run_sftp_download(
            &parsed,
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
            adopted_filename,
        ),
    }
}

pub(crate) fn initial_part_path(dir: &str, out: &str, uri: &str) -> Option<PathBuf> {
    let parsed = parse_ftp_uri(uri).ok()?;
    Some(super::ftp_download::part_path_for(
        std::path::Path::new(dir),
        &super::ftp_download::output_filename(&parsed.path, out),
    ))
}

#[cfg(test)]
mod ftp_wrapper_tests {
    use super::*;

    #[test]
    fn the_first_part_path_follows_the_name_or_the_remote_path() {
        assert_eq!(
            initial_part_path("/d", "", "ftp://h/pub/My%20File.iso"),
            Some(PathBuf::from("/d/My File.iso.part"))
        );
        assert_eq!(
            initial_part_path("/d", "named.iso", "sftp://h/pub/file.iso"),
            Some(PathBuf::from("/d/named.iso.part"))
        );
        assert_eq!(initial_part_path("/d", "", "http://h/file.iso"), None);
    }

    #[test]
    fn sftp_wrapper_uses_ssh_sftp_pipeline() {
        let dir = std::env::temp_dir().join(format!(
            "risuko-sftp-wrapper-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut options = Map::new();
        options.insert("max-tries".into(), Value::from(1));
        let err = run_ftp_download(
            "sftp://127.0.0.1:1/file.bin",
            dir.to_str().unwrap(),
            "",
            &options,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU32::new(0)),
            super::super::mirror::CancelToken::new(),
            Arc::new(super::super::limits::RateLimiter::unlimited()),
            Arc::new(super::super::limits::RateLimiter::unlimited()),
            Arc::new(super::super::mirror::Mutex::new(None)),
        )
        .unwrap_err();
        assert!(err.contains("SSH connect failed"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
