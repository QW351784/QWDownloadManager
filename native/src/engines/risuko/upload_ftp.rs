//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/upload/ftp.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：FtpClient 为同步实现；上传先写 `<remote>.part` 后 RNFR/RNTO 原子改名，失败清理并重试改名一次；
//! `UploadSink` 为同步 trait。

use std::io::{Read, Write};
use std::net::TcpStream;

use super::ftp_client::{FtpClient, FtpError};
use super::upload_sink::{
    validate_remote_base_path, validate_remote_relative, FtpConfig, UploadControl, UploadError,
    UploadFile, UploadSink,
};

const COPY_BUF: usize = 64 * 1024;

fn ftp_error(context: &str, error: &FtpError) -> UploadError {
    let message = format!("{context}: {error}");
    match error {
        FtpError::UnexpectedResponse(reply) if reply.body.first() == Some(&b'5') => {
            UploadError::fatal(message)
        }
        FtpError::UnexpectedResponse(_) | FtpError::ConnectionError(_) | FtpError::BadResponse => {
            UploadError::transient(message)
        }
        FtpError::SecureError(_)
        | FtpError::InvalidAddress(_)
        | FtpError::DataConnectionAlreadyOpen => UploadError::fatal(message),
    }
}

pub struct FtpSink {
    cfg: FtpConfig,
}

fn is_implicit_ftps_port(port: u16) -> bool {
    port == 990
}

impl FtpSink {
    pub fn new(cfg: FtpConfig) -> Result<Self, String> {
        if cfg.host.trim().is_empty() {
            return Err("FTP host is empty".into());
        }
        validate_remote_base_path(&cfg.base_path)?;
        Ok(Self { cfg })
    }

    fn user(&self) -> String {
        if self.cfg.username.trim().is_empty() {
            "anonymous".to_string()
        } else {
            self.cfg.username.clone()
        }
    }

    fn pass(&self) -> String {
        if self.cfg.password.is_empty() {
            "risuko@".to_string()
        } else {
            self.cfg.password.clone()
        }
    }

    fn full_remote(&self, remote_relative: &str) -> String {
        let base = self.cfg.base_path.trim_end_matches('/');
        let rel = remote_relative.trim_start_matches('/');
        if base.is_empty() {
            rel.to_string()
        } else {
            format!("{base}/{rel}")
        }
    }

    fn result_url(&self, remote: &str) -> String {
        let scheme = if self.cfg.secure { "ftps" } else { "ftp" };
        format!(
            "{scheme}://{}@{}:{}/{}",
            self.user(),
            self.cfg.host,
            self.cfg.port,
            remote.trim_start_matches('/')
        )
    }

    fn connect(&self) -> Result<FtpClient, UploadError> {
        let addr = format!("{}:{}", self.cfg.host, self.cfg.port);
        let mut ftp = if self.cfg.secure {
            let res = if is_implicit_ftps_port(self.cfg.port) {
                FtpClient::connect_secure_implicit(&addr, &self.cfg.host, self.cfg.insecure)
            } else {
                FtpClient::connect(&addr)
                    .and_then(|c| c.into_secure(&self.cfg.host, self.cfg.insecure))
            };
            res.map_err(|e| {
                let err = ftp_error("FTPS connect failed", &e);
                if err.message.contains("timed out") {
                    UploadError::transient(err.message)
                } else {
                    err
                }
            })?
        } else {
            FtpClient::connect(&addr).map_err(|e| ftp_error("FTP connect failed", &e))?
        };
        ftp.set_passive_nat_workaround(true);
        Ok(ftp)
    }

    fn ensure_dirs(&self, ftp: &mut FtpClient, full_path: &str) {
        let parent = match full_path.rsplit_once('/') {
            Some((p, _)) if !p.is_empty() => p.to_string(),
            _ => return,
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
            let _ = ftp.mkdir(&accum);
        }
    }

    fn copy_to(
        &self,
        ftp: &mut FtpClient,
        local: &std::path::Path,
        remote: &str,
        size: u64,
        ctl: &UploadControl,
    ) -> Result<(), UploadError> {
        let mut local_file = std::fs::File::open(local)
            .map_err(|e| UploadError::fatal(format!("open {}: {e}", local.display())))?;

        let part_remote = format!("{remote}.part");
        let mut writer = ftp
            .put_with_stream(&part_remote)
            .map_err(|e| ftp_error(&format!("FTP STOR {part_remote}"), &e))?;

        let mut buf = vec![0u8; COPY_BUF];
        let mut sent: u64 = 0;
        let copy_res: Result<(), UploadError> = (|| {
            loop {
                if ctl.cancel.is_cancelled() {
                    return Err(UploadError::fatal("cancelled"));
                }
                let n = local_file
                    .read(&mut buf)
                    .map_err(|e| UploadError::fatal(format!("local read: {e}")))?;
                if n == 0 {
                    break;
                }
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| UploadError::transient(format!("FTP write: {e}")))?;
                sent += n as u64;
                ctl.report(sent, size.max(sent));
            }
            writer
                .flush()
                .map_err(|e| UploadError::transient(format!("FTP flush: {e}")))?;
            Ok(())
        })();

        if let Err(e) = copy_res {
            let _ = ftp.finish_stream(writer);
            let _ = ftp.rm(&part_remote);
            return Err(e);
        }
        ftp.finish_stream(writer)
            .map_err(|e| ftp_error("FTP finalize", &e))?;

        if ftp.rename(&part_remote, remote).is_err() {
            let _ = ftp.rm(remote);
            ftp.rename(&part_remote, remote)
                .map_err(|e| ftp_error(&format!("FTP rename {part_remote} -> {remote}"), &e))?;
        }
        Ok(())
    }
}

impl UploadSink for FtpSink {
    fn upload(&self, file: &UploadFile, ctl: &UploadControl) -> Result<String, UploadError> {
        if ctl.cancel.is_cancelled() {
            return Err(UploadError::fatal("cancelled"));
        }
        let safe_rel =
            validate_remote_relative(&file.remote_relative).map_err(UploadError::fatal)?;
        let remote = self.full_remote(&safe_rel);
        let size = file.size;
        let user = self.user();
        let pass = self.pass();

        let mut ftp = self.connect()?;
        ftp.login(&user, &pass)
            .map_err(|e| ftp_error("FTP login failed", &e))?;
        ftp.binary_mode()
            .map_err(|e| ftp_error("FTP binary mode", &e))?;
        self.ensure_dirs(&mut ftp, &remote);
        self.copy_to(&mut ftp, &file.local_path, &remote, size, ctl)?;
        let _ = ftp.quit();
        ctl.report(size, size);
        Ok(self.result_url(&remote))
    }

    fn test(&self) -> Result<(), String> {
        let user = self.user();
        let pass = self.pass();
        let mut ftp = self.connect().map_err(|e| e.message)?;
        ftp.login(&user, &pass)
            .map_err(|e| format!("FTP login failed: {e}"))?;
        ftp.pwd().map_err(|e| format!("FTP PWD: {e}"))?;
        let _ = ftp.quit();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(host: &str, user: &str, pass: &str, base: &str, secure: bool) -> FtpConfig {
        FtpConfig {
            host: host.into(),
            port: if secure { 990 } else { 21 },
            username: user.into(),
            password: pass.into(),
            base_path: base.into(),
            secure,
            insecure: false,
        }
    }

    fn reply(code: u16) -> FtpError {
        FtpError::UnexpectedResponse(super::super::ftp_client::Response::new(
            code,
            format!("{code} reply").into_bytes(),
        ))
    }

    #[test]
    fn permanent_replies_are_fatal_and_temporary_ones_retry() {
        for code in [550, 553, 552, 530, 532, 534, 554] {
            assert!(!ftp_error("x", &reply(code)).retryable, "{code}");
        }
        for code in [421, 425, 426, 451, 431] {
            assert!(ftp_error("x", &reply(code)).retryable, "{code}");
        }
    }

    #[test]
    fn dropped_connections_retry_and_bad_addresses_do_not() {
        let dropped =
            FtpError::ConnectionError(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert!(ftp_error("x", &dropped).retryable);
        assert!(ftp_error("x", &FtpError::BadResponse).retryable);
        assert!(!ftp_error("x", &FtpError::InvalidAddress("nope".into())).retryable);
        assert!(!ftp_error("x", &FtpError::SecureError("bad cert".into())).retryable);
    }

    #[test]
    fn only_port_990_is_implicit_ftps() {
        assert!(is_implicit_ftps_port(990));
        assert!(!is_implicit_ftps_port(21));
        assert!(!is_implicit_ftps_port(2121));
    }

    #[test]
    fn config_helpers_match_upstream() {
        assert!(FtpSink::new(cfg("", "u", "p", "", false)).is_err());
        assert!(FtpSink::new(cfg("ftp.example.com", "", "", "", false)).is_ok());
        let s = FtpSink::new(cfg("ftp.example.com", "", "", "/uploads/", false)).unwrap();
        assert_eq!(s.user(), "anonymous");
        assert_eq!(s.pass(), "risuko@");
        assert_eq!(s.full_remote("/file.bin"), "/uploads/file.bin");
        assert_eq!(
            s.result_url("/uploads/file.bin"),
            "ftp://anonymous@ftp.example.com:21/uploads/file.bin"
        );
        let s = FtpSink::new(cfg("ftp.example.com", "alice", "p", "", true)).unwrap();
        assert_eq!(
            s.result_url("file.bin"),
            "ftps://alice@ftp.example.com:990/file.bin"
        );
    }
}
