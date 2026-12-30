//! 逐行移植自 Ghost Downloader 3 `features/ftp_pack/{config.py,pack.py,task.py}`。
//!
//! 保留 FTP/FTPS 连接模式回退、UTF-8/GB18030 编码回退、MLST/LIST/SIZE 探测、
//! 目录递归列表、REST 探测、24 字节 `.ghd` 断点记录、Range 已知/未知长度分片、
//! 不支持 REST 时的单流降级、慢分片再拆分与自动加速。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use url::Url;

use super::filesystem::to_safe_filename;
use super::http::{NOT_SUPPORTED, UNKNOWN};
use super::runner::{RunHooks, RunOutcome};
use super::task::{to_scheme, Task, TaskError, TaskFile, TaskOptions, TaskStatus, TaskStep};
use crate::engines::risuko::ftp_client::{
    tcp_connect_via_socks, DataStream, FtpClient, FtpError, Response, SocksProxy,
};

/// 对应上游 `FATAL_IO_ERRNO`；同时兼容 Windows 磁盘错误码。
pub const FATAL_IO_ERRNO: &[i32] = &[5, 28, 30, 122];
pub const FTP_CONNECTION_TIMEOUT: Duration = Duration::from_secs(15);
pub const FTP_SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
pub const FTP_PATH_TIMEOUT: Duration = Duration::from_secs(30);
pub const FTP_RETRY_DELAY: Duration = Duration::from_secs(5);
pub const FTP_DEFAULT_PORT: u16 = 21;
pub const FTPS_DEFAULT_PORT: u16 = 990;
pub const MAX_REASSIGN_SIZE_KB: i64 = 512;
pub const PROXY_SCHEMES: &[&str] = &["socks4", "socks4a", "socks5", "socks5h"];
/// 对应 `cfg.preBlockNum` 默认值，供 `FtpStep::fromFile` 等场景使用。
pub const PRE_BLOCK_NUM: u16 = 8;

/// FTP 超时配置。默认值与上游模块常量一致；测试可注入更短超时。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FtpTimeouts {
    pub connection_timeout: Duration,
    pub socket_timeout: Duration,
    pub path_timeout: Duration,
}

impl Default for FtpTimeouts {
    fn default() -> Self {
        Self {
            connection_timeout: FTP_CONNECTION_TIMEOUT,
            socket_timeout: FTP_SOCKET_TIMEOUT,
            path_timeout: FTP_PATH_TIMEOUT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FtpEncoding {
    Utf8,
    Gb18030,
}

impl FtpEncoding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Gb18030 => "gb18030",
        }
    }

    fn encode(self, text: &str) -> Vec<u8> {
        match self {
            Self::Utf8 => text.as_bytes().to_vec(),
            // WHATWG 的 GBK 解码器在 encoding_rs 中即 GB18030 解码器。
            Self::Gb18030 => encoding_rs::GBK.encode(text).0.into_owned(),
        }
    }

    fn decode(self, bytes: &[u8]) -> Result<String, FtpOpError> {
        match self {
            Self::Utf8 => std::str::from_utf8(bytes)
                .map(str::to_string)
                .map_err(|error| FtpOpError::Encoding(error.to_string())),
            Self::Gb18030 => {
                let (text, _, had_errors) = encoding_rs::GBK.decode(bytes);
                if had_errors {
                    Err(FtpOpError::Encoding(
                        "FTP 数据不是有效的 GB18030 编码".to_string(),
                    ))
                } else {
                    Ok(text.into_owned())
                }
            }
        }
    }
}

#[derive(Debug)]
enum FtpOpError {
    Task(TaskError),
    Status(u16),
    Timeout,
    Encoding(String),
    Other(String),
}

impl FtpOpError {
    fn from_ftp(error: FtpError) -> Self {
        match error {
            FtpError::UnexpectedResponse(response) => Self::Status(response.code),
            FtpError::ConnectionError(error) => {
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) {
                    Self::Timeout
                } else {
                    Self::Other(error.to_string())
                }
            }
            FtpError::BadResponse => Self::Other("Bad response".to_string()),
            FtpError::SecureError(message) => Self::Other(message),
            FtpError::InvalidAddress(message) => Self::Other(message),
            FtpError::DataConnectionAlreadyOpen => {
                Self::Other("Data connection already open".to_string())
            }
        }
    }

    fn is_encoding(&self) -> bool {
        matches!(self, Self::Encoding(_))
    }

    fn status(&self) -> Option<u16> {
        match self {
            Self::Status(code) => Some(*code),
            _ => None,
        }
    }
}

/// 对应 `task.py::toTaskError`。
fn to_task_error(error: &FtpOpError) -> TaskError {
    match error {
        FtpOpError::Task(error) => error.clone(),
        FtpOpError::Timeout => TaskError::new("FTP 连接超时"),
        FtpOpError::Status(code) => match *code {
            530 => TaskError::new("FTP 登录认证失败"),
            550 => TaskError::new("FTP 路径不存在或无权访问"),
            _ => TaskError::new("FTP 服务器返回了错误（{code}）")
                .with_param("code", format!("{code:03}")),
        },
        FtpOpError::Encoding(detail) | FtpOpError::Other(detail) => {
            let detail = if detail.is_empty() {
                "FTP 错误"
            } else {
                detail.as_str()
            };
            TaskError::new("FTP 错误：{detail}").with_param("detail", detail)
        }
    }
}

fn is_fatal_io(error: &io::Error) -> bool {
    match error.raw_os_error() {
        Some(code) => FATAL_IO_ERRNO.contains(&code) || matches!(code, 39 | 112 | 129),
        None => false,
    }
}

fn socket_addr_string(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// 对应上游 `cfg.proxy(PROXY_SCHEMES)`：`Auto` 读取环境代理，自定义值只接受 SOCKS 协议。
fn select_ftp_proxy(proxy_server: &str, auto_url: Option<&str>) -> Option<SocksProxy> {
    let trimmed = proxy_server.trim();
    if trimmed.is_empty() || trimmed == "Off" {
        return None;
    }
    let candidate = if trimmed.eq_ignore_ascii_case("Auto") {
        auto_url?.trim()
    } else {
        trimmed
    };
    let scheme = candidate.split_once("://")?.0.to_ascii_lowercase();
    if !PROXY_SCHEMES.contains(&scheme.as_str()) {
        return None;
    }
    SocksProxy::parse(candidate)
}

fn current_ftp_proxy() -> Option<SocksProxy> {
    let auto_url = std::env::var("ALL_PROXY")
        .ok()
        .or_else(|| std::env::var("all_proxy").ok());
    select_ftp_proxy(
        &super::current_general_config().proxy_server,
        auto_url.as_deref(),
    )
}

#[derive(Clone, Debug)]
pub struct FtpConnectionInfo {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub source_path: String,
    pub has_port: bool,
    pub encoding: FtpEncoding,
    pub verify_ssl: bool,
    pub timeouts: FtpTimeouts,
}

impl FtpConnectionInfo {
    pub fn new(
        scheme: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        password: impl Into<String>,
        source_path: impl Into<String>,
        has_port: bool,
    ) -> Self {
        Self {
            scheme: scheme.into(),
            host: host.into(),
            port,
            username: username.into(),
            password: password.into(),
            source_path: source_path.into(),
            has_port,
            encoding: FtpEncoding::Utf8,
            verify_ssl: false,
            timeouts: FtpTimeouts::default(),
        }
    }

    fn connect(&self) -> Result<FtpSession, TaskError> {
        #[derive(Clone, Copy)]
        enum TlsMode {
            Plain,
            Explicit,
            Implicit,
        }

        let scheme = self.scheme.to_ascii_lowercase();
        let attempts: Vec<(u16, TlsMode)> = if scheme != "ftps" {
            vec![(self.port, TlsMode::Plain)]
        } else if !self.has_port {
            vec![
                (FTP_DEFAULT_PORT, TlsMode::Explicit),
                (FTPS_DEFAULT_PORT, TlsMode::Implicit),
            ]
        } else if self.port == FTPS_DEFAULT_PORT {
            vec![(self.port, TlsMode::Implicit)]
        } else {
            vec![
                (self.port, TlsMode::Explicit),
                (self.port, TlsMode::Implicit),
            ]
        };

        let proxy = current_ftp_proxy();
        let mut connected: Option<FtpClient> = None;
        for (index, (port, mode)) in attempts.iter().enumerate() {
            let address = socket_addr_string(&self.host, *port);
            let connect_tcp = || -> Result<TcpStream, FtpError> {
                let tcp = tcp_connect_via_socks(
                    &address,
                    proxy.as_ref().expect("proxy checked"),
                    self.timeouts.connection_timeout,
                    self.timeouts.socket_timeout,
                )
                .map_err(FtpError::ConnectionError)?;
                Ok(tcp)
            };
            let result = match mode {
                TlsMode::Plain => {
                    let mut result = if proxy.is_some() {
                        connect_tcp().and_then(|tcp| {
                            FtpClient::connect_with_stream_and_timeouts(
                                tcp,
                                self.timeouts.connection_timeout,
                                self.timeouts.socket_timeout,
                            )
                        })
                    } else {
                        FtpClient::connect_with_timeouts(
                            &address,
                            self.timeouts.connection_timeout,
                            self.timeouts.socket_timeout,
                        )
                    };
                    if let (Ok(client), Some(proxy)) = (result.as_mut(), proxy.clone()) {
                        client.set_socks_proxy(Some(proxy));
                    }
                    result
                }
                TlsMode::Implicit => {
                    let mut result = if proxy.is_some() {
                        connect_tcp().and_then(|tcp| {
                            FtpClient::connect_secure_implicit_with_stream_timeouts(
                                tcp,
                                &self.host,
                                !self.verify_ssl,
                                self.timeouts.connection_timeout,
                                self.timeouts.socket_timeout,
                            )
                        })
                    } else {
                        FtpClient::connect_secure_implicit_with_timeouts(
                            &address,
                            &self.host,
                            !self.verify_ssl,
                            self.timeouts.connection_timeout,
                            self.timeouts.socket_timeout,
                        )
                    };
                    if let (Ok(client), Some(proxy)) = (result.as_mut(), proxy.clone()) {
                        client.set_socks_proxy(Some(proxy));
                    }
                    result
                }
                TlsMode::Explicit => {
                    let mut result = if proxy.is_some() {
                        connect_tcp().and_then(|tcp| {
                            FtpClient::connect_with_stream_and_timeouts(
                                tcp,
                                self.timeouts.connection_timeout,
                                self.timeouts.socket_timeout,
                            )
                        })
                    } else {
                        FtpClient::connect_with_timeouts(
                            &address,
                            self.timeouts.connection_timeout,
                            self.timeouts.socket_timeout,
                        )
                    };
                    if let (Ok(client), Some(proxy)) = (result.as_mut(), proxy.clone()) {
                        client.set_socks_proxy(Some(proxy));
                    }
                    result.and_then(|client| client.into_secure(&self.host, !self.verify_ssl))
                }
            };
            match result {
                Ok(client) => {
                    connected = Some(client);
                    break;
                }
                Err(error) => {
                    let error = FtpOpError::from_ftp(error);
                    if index + 1 == attempts.len() {
                        return Err(to_task_error(&error));
                    }
                }
            }
        }
        let Some(mut client) = connected else {
            return Err(to_task_error(&FtpOpError::Other(
                "无法建立 FTP 连接".to_string(),
            )));
        };

        let user_bytes = self.encoding.encode(&self.username);
        let pass_bytes = self.encoding.encode(&self.password);
        if let Err(error) = client.login_bytes(&user_bytes, &pass_bytes) {
            return Err(to_task_error(&FtpOpError::from_ftp(error)));
        }
        if self.encoding == FtpEncoding::Utf8 {
            // 上游 `with suppress(aioftp.StatusCodeError)`：非 2xx 忽略，连接错误仍向上抛。
            match client.send_raw_line(b"OPTS UTF8 ON") {
                Ok(_) => {}
                Err(FtpError::UnexpectedResponse(_)) => {}
                Err(error) => return Err(to_task_error(&FtpOpError::from_ftp(error))),
            }
        }
        Ok(FtpSession {
            client,
            encoding: self.encoding,
        })
    }
}

struct FtpSession {
    client: FtpClient,
    encoding: FtpEncoding,
}

impl FtpSession {
    fn command(&mut self, text: &str) -> Result<Response, FtpOpError> {
        let line = self.encoding.encode(text);
        self.client
            .send_raw_line(&line)
            .map_err(FtpOpError::from_ftp)
    }

    fn data_command(&mut self, text: &str) -> Result<DataStream, FtpOpError> {
        let line = self.encoding.encode(text);
        self.client
            .open_data_line(&line)
            .map_err(FtpOpError::from_ftp)
    }

    fn list_command_text(&mut self, command: &str) -> Result<String, FtpOpError> {
        let mut stream = self.data_command(command)?;
        let mut data = Vec::new();
        if let Err(error) = stream.read_to_end(&mut data) {
            drop(stream);
            return Err(FtpOpError::from_ftp(FtpError::ConnectionError(error)));
        }
        self.client
            .finish_stream(stream)
            .map_err(FtpOpError::from_ftp)?;
        self.encoding.decode(&data)
    }

    fn download_stream(
        &mut self,
        remote_path: &str,
        offset: Option<i64>,
    ) -> Result<DataStream, FtpOpError> {
        let response = self.command("TYPE I")?;
        if response.code != 200 {
            return Err(FtpOpError::Status(response.code));
        }
        if let Some(offset) = offset {
            if offset > 0 {
                let response = self.command(&format!("REST {offset}"))?;
                if response.code != 350 {
                    return Err(FtpOpError::Status(response.code));
                }
            }
        }
        self.data_command(&format!("RETR {remote_path}"))
    }

    fn quit_ignore(&mut self) {
        let _ = self.client.quit();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FtpEntryKind {
    File,
    Dir,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FtpStat {
    kind: FtpEntryKind,
    size: Option<i64>,
}

fn parse_facts(facts: &str) -> Option<FtpStat> {
    let mut kind = None;
    let mut size = None;
    for part in facts.split(';') {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "type" => {
                kind = Some(match value.trim().to_ascii_lowercase().as_str() {
                    "file" => FtpEntryKind::File,
                    "dir" | "cdir" | "pdir" => FtpEntryKind::Dir,
                    _ => FtpEntryKind::Other,
                });
            }
            "size" => {
                size = value.trim().parse::<i64>().ok();
            }
            _ => {}
        }
    }
    kind.map(|kind| FtpStat { kind, size })
}

fn parse_facts_line(line: &str) -> Option<(String, FtpStat)> {
    let line = line.trim_end_matches('\r');
    if line.is_empty() {
        return None;
    }
    let (facts, name) = line.split_once(' ')?;
    if !facts.contains("type=") {
        return None;
    }
    let stat = parse_facts(facts)?;
    let name = name.to_string();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some((name, stat))
}

fn parse_mlst_text(text: &str) -> Option<FtpStat> {
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.contains("type=") {
            continue;
        }
        if let Some((facts, _)) = trimmed.split_once(' ') {
            if let Some(stat) = parse_facts(facts) {
                return Some(stat);
            }
        } else if let Some(stat) = parse_facts(trimmed.trim_end_matches(';')) {
            return Some(stat);
        }
    }
    None
}

fn parse_mlsd_entries(text: &str) -> Vec<(String, FtpStat)> {
    text.lines().filter_map(parse_facts_line).collect()
}

fn parse_list_entries(text: &str) -> Vec<(String, FtpStat)> {
    let mut entries = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some((facts, name)) = line.split_once(' ') {
            if facts.contains("type=") {
                if let Some(stat) = parse_facts(facts) {
                    let name = name.to_string();
                    if !name.is_empty() && name != "." && name != ".." {
                        entries.push((name, stat));
                    }
                }
                continue;
            }
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 9 {
            continue;
        }
        let perm = fields[0];
        let kind = if perm.starts_with('d') {
            FtpEntryKind::Dir
        } else if perm.starts_with('-') {
            FtpEntryKind::File
        } else {
            FtpEntryKind::Other
        };
        let size = fields[4].parse::<i64>().ok();
        let name = fields[8..].join(" ");
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        entries.push((name, FtpStat { kind, size }));
    }
    entries
}

fn parse_size_reply(body: &[u8], encoding: FtpEncoding) -> Result<i64, FtpOpError> {
    let text = encoding.decode(body)?;
    let mut parts = text.split_whitespace();
    let first = parts.next().unwrap_or("");
    let value = if first.len() == 3 && first.chars().all(|c| c.is_ascii_digit()) {
        parts.next().unwrap_or("")
    } else {
        first
    };
    value
        .parse::<i64>()
        .map_err(|_| FtpOpError::Encoding(format!("无效的 SIZE 响应：{text}")))
}

fn parent_path(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, _)) => {
            if parent.is_empty() {
                "/".to_string()
            } else {
                parent.to_string()
            }
        }
        None => ".".to_string(),
    }
}

fn posix_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return String::new();
    }
    trimmed.rsplit('/').next().unwrap_or("").to_string()
}

fn join_posix(base: &str, name: &str) -> String {
    if base == "/" {
        format!("/{name}")
    } else if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

fn relative_to_source(source: &str, remote: &str) -> String {
    if source == "/" {
        return remote.trim_start_matches('/').to_string();
    }
    let prefix = format!("{}/", source.trim_end_matches('/'));
    remote
        .strip_prefix(&prefix)
        .map(str::to_string)
        .unwrap_or_else(|| posix_basename(remote))
}

impl FtpSession {
    fn stat(&mut self, path: &str) -> Result<FtpStat, FtpOpError> {
        let reply = self.command(&format!("MLST {path}"))?;
        let mlst_code = reply.code;
        if (200..300).contains(&reply.code) {
            let text = self.encoding.decode(&reply.body)?;
            if let Some(stat) = parse_mlst_text(&text) {
                return Ok(stat);
            }
        }

        // aioftp 的 stat 在 MLST 不可用时回退到父目录 LIST。
        let parent = parent_path(path);
        let text = self.list_command_text(&format!("LIST {parent}"))?;
        let target = posix_basename(path);
        if let Some((_, stat)) = parse_list_entries(&text)
            .into_iter()
            .find(|(name, _)| *name == target)
        {
            return Ok(stat);
        }
        Err(FtpOpError::Status(if (300..600).contains(&mlst_code) {
            mlst_code
        } else {
            550
        }))
    }

    fn list_directory(&mut self, directory: &str) -> Result<Vec<(String, FtpStat)>, FtpOpError> {
        match self.list_command_text(&format!("MLSD {directory}")) {
            Ok(text) => Ok(parse_mlsd_entries(&text)),
            Err(FtpOpError::Status(_)) => {
                let text = self.list_command_text(&format!("LIST {directory}"))?;
                Ok(parse_list_entries(&text))
            }
            Err(error) => Err(error),
        }
    }
}

fn probe_path(
    session: &mut FtpSession,
    path: &str,
    is_folder: bool,
) -> Result<(&'static str, i64), FtpOpError> {
    if path == "/" {
        return Ok(("dir", UNKNOWN));
    }
    if is_folder {
        let response = session.command(&format!("CWD {path}"))?;
        if !(200..300).contains(&response.code) {
            return Err(FtpOpError::Status(response.code));
        }
        return Ok(("dir", UNKNOWN));
    }

    // 不少站点禁用 MLST/LIST，且 vsftpd 等要求先切 TYPE I 才允许 SIZE。
    let response = session.command("TYPE I")?;
    if response.code != 200 {
        return Err(FtpOpError::Status(response.code));
    }
    let size_response = session.command(&format!("SIZE {path}"))?;
    let size_code;
    if size_response.code == 213 {
        let size = parse_size_reply(&size_response.body, session.encoding)?;
        return Ok(("file", if size > 0 { size } else { UNKNOWN }));
    } else if (500..600).contains(&size_response.code) {
        size_code = size_response.code;
    } else {
        return Err(FtpOpError::Status(size_response.code));
    }

    let cwd = session.command(&format!("CWD {path}"))?;
    if (200..300).contains(&cwd.code) {
        return Ok(("dir", UNKNOWN));
    }
    // 仅在服务器不支持 SIZE（50x）时回退 stat，550 说明路径不存在或无权访问。
    if !(500..=509).contains(&size_code) {
        return Err(FtpOpError::Status(cwd.code));
    }

    let info = session.stat(path)?;
    match info.kind {
        FtpEntryKind::Dir => Ok(("dir", UNKNOWN)),
        FtpEntryKind::Other => Err(FtpOpError::Task(TaskError::new(
            "当前 FTP 路径既不是普通文件，也不是目录",
        ))),
        FtpEntryKind::File => {
            let size = info.size.unwrap_or(0).max(0);
            Ok(("file", if size > 0 { size } else { UNKNOWN }))
        }
    }
}

fn probe_rest(session: &mut FtpSession) -> bool {
    match session.command("TYPE I") {
        Ok(response) if response.code == 200 => {}
        _ => return false,
    }
    match session.command("REST 1") {
        Ok(response) => response.code == 350,
        Err(_) => false,
    }
}

fn list_recursive(session: &mut FtpSession, root: &str) -> Result<Vec<(String, i64)>, FtpOpError> {
    fn visit(
        session: &mut FtpSession,
        directory: &str,
        files: &mut Vec<(String, i64)>,
        visited: &mut HashSet<String>,
    ) -> Result<(), FtpOpError> {
        if !visited.insert(directory.to_string()) {
            return Ok(());
        }
        let entries = session.list_directory(directory)?;
        let mut subdirs = Vec::new();
        for (name, stat) in entries {
            let remote = join_posix(directory, &name);
            match stat.kind {
                FtpEntryKind::Dir => {
                    if name != "." && name != ".." {
                        subdirs.push(remote);
                    }
                }
                FtpEntryKind::File => {
                    files.push((remote, stat.size.unwrap_or(0).max(0)));
                }
                FtpEntryKind::Other => {}
            }
        }
        for subdir in subdirs {
            visit(session, &subdir, files, visited)?;
        }
        Ok(())
    }

    let mut files = Vec::new();
    let mut visited = HashSet::new();
    visit(session, root, &mut files, &mut visited)?;
    Ok(files)
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

fn url_decode_lossy(value: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(value)).into_owned()
}

fn normalize_posix_path(input: &str) -> String {
    let absolute = input.starts_with('/');
    let mut parts = Vec::new();
    for part in input.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        parts.push(part);
    }
    if absolute {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn to_posix_path(value: &str) -> String {
    value.replace('\\', "/")
}

// ---------------------------------------------------------------------------
// FtpSubworker / FtpFile / FtpStep（对应 task.py）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FtpSubworker {
    pub index: usize,
    pub start: i64,
    pub end: i64,
    pub received_bytes: i64,
}

impl FtpSubworker {
    pub fn new(index: usize, start: i64, end: i64) -> Self {
        Self {
            index,
            start,
            end,
            received_bytes: 0,
        }
    }

    pub fn position(&self) -> i64 {
        self.start + self.received_bytes
    }
}

fn encode_record_bytes(subworkers: &[FtpSubworker]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(subworkers.len() * 24);
    for subworker in subworkers {
        bytes.extend_from_slice(&(subworker.start as u64).to_le_bytes());
        bytes.extend_from_slice(&(subworker.position() as u64).to_le_bytes());
        bytes.extend_from_slice(&(subworker.end as u64).to_le_bytes());
    }
    bytes
}

fn parse_record_bytes(bytes: &[u8]) -> Option<Vec<FtpSubworker>> {
    if bytes.len() % 24 != 0 {
        return None;
    }
    let mut result = Vec::with_capacity(bytes.len() / 24);
    for chunk in bytes.chunks_exact(24) {
        let start = u64::from_le_bytes(chunk[0..8].try_into().ok()?) as i64;
        let position = u64::from_le_bytes(chunk[8..16].try_into().ok()?) as i64;
        let end = u64::from_le_bytes(chunk[16..24].try_into().ok()?) as i64;
        result.push(FtpSubworker {
            index: result.len(),
            start,
            end,
            received_bytes: position - start,
        });
    }
    Some(result)
}

fn load_record_from(path: &Path) -> Vec<FtpSubworker> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    parse_record_bytes(&bytes).unwrap_or_default()
}

fn write_record_file(path: &Path, subworkers: &[FtpSubworker]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(&encode_record_bytes(subworkers))?;
    file.flush()
}

fn delete_record_file(path: &Path) {
    if path.is_file() || path.is_symlink() {
        let _ = fs::remove_file(path);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FtpFile {
    pub index: i32,
    pub relative_path: String,
    pub size: i64,
    pub selected: bool,
    pub downloaded_bytes: u64,
    pub completed: bool,
    pub remote_path: String,
}

impl FtpFile {
    pub fn new(
        index: i32,
        remote_path: impl Into<String>,
        relative_path: impl Into<String>,
        size: i64,
    ) -> Self {
        Self {
            index,
            relative_path: to_posix_path(&relative_path.into()),
            size: size.max(0),
            selected: true,
            downloaded_bytes: 0,
            completed: false,
            remote_path: to_posix_path(&remote_path.into()),
        }
    }

    pub fn to_task_file(&self) -> TaskFile {
        TaskFile {
            index: self.index,
            relative_path: self.relative_path.clone(),
            size: self.size.max(0) as u64,
            selected: self.selected,
            downloaded_bytes: self.downloaded_bytes,
            completed: self.completed,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FtpStep {
    pub base: TaskStep,
    pub file_index: i32,
    pub remote_path: String,
    pub file_size: i64,
    pub can_use_range_requests: bool,
    pub is_accelerated: bool,
    pub subworker_count: u16,
    pub task_output_path: PathBuf,
    pub subworkers: Vec<FtpSubworker>,
}

impl FtpStep {
    pub fn new(
        step_index: i32,
        file_index: i32,
        remote_path: impl Into<String>,
        file_size: i64,
        can_use_range_requests: bool,
        subworker_count: u16,
    ) -> Self {
        let mut base = TaskStep::new(step_index);
        base.file_index = Some(file_index);
        base.can_pause = can_use_range_requests;
        Self {
            base,
            file_index,
            remote_path: to_posix_path(&remote_path.into()),
            file_size: file_size.max(0),
            can_use_range_requests,
            is_accelerated: false,
            subworker_count,
            task_output_path: PathBuf::new(),
            subworkers: Vec::new(),
        }
    }

    pub fn output_path(&self) -> PathBuf {
        self.task_output_path.clone()
    }

    pub fn record_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.ghd", self.output_path().display()))
    }

    pub fn can_pause(&self) -> bool {
        self.can_use_range_requests
    }

    pub fn set_options(&mut self, subworker_count: Option<u16>) {
        if let Some(value) = subworker_count {
            self.subworker_count = value;
        }
    }

    pub fn set_status(&mut self, status: TaskStatus) {
        if status == TaskStatus::Completed && self.file_size > 0 {
            self.base.received_bytes = self.file_size as u64;
        }
        self.base.set_status(status);
    }

    pub fn load_record(&self) -> Vec<FtpSubworker> {
        load_record_from(&self.record_path())
    }

    pub fn save_record(&self) -> io::Result<()> {
        write_record_file(&self.record_path(), &self.subworkers)
    }

    fn delete_record(&self) {
        delete_record_file(&self.record_path());
    }

    pub fn build_subworkers(&self) -> Vec<FtpSubworker> {
        if !self.can_use_range_requests {
            return vec![FtpSubworker::new(0, 0, NOT_SUPPORTED)];
        }
        if self.file_size <= 0 {
            return vec![FtpSubworker::new(0, 0, UNKNOWN)];
        }
        let count = (self.subworker_count as i64).min(self.file_size).max(1);
        let chunk_size = self.file_size / count;
        if chunk_size <= 0 {
            return vec![FtpSubworker::new(0, 0, (self.file_size - 1).max(0))];
        }
        let mut subworkers = Vec::with_capacity(count as usize);
        let mut start = 0i64;
        for index in 0..count - 1 {
            let end = start + chunk_size - 1;
            subworkers.push(FtpSubworker::new(index as usize, start, end));
            start = end + 1;
        }
        subworkers.push(FtpSubworker::new(
            (count - 1) as usize,
            start,
            self.file_size - 1,
        ));
        subworkers
    }

    /// 对应 `FtpStep.run`：阻塞线程版 subworker、每秒进度/记录、暂停恢复与自动加速。
    fn run(
        &mut self,
        hooks: RunHooks,
        connection_info: &FtpConnectionInfo,
    ) -> Result<RunOutcome, TaskError> {
        self.is_accelerated = false;
        self.base.speed = 0;

        let record_path = self.record_path();
        let output_path = self.output_path();
        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|error| {
                    TaskError::new("无法创建下载目录：{detail}").with_param("detail", error)
                })?;
            }
        }

        let mut restored = false;
        let mut initial_subworkers = Vec::new();
        if self.can_use_range_requests {
            let loaded = load_record_from(&record_path);
            if !loaded.is_empty() {
                initial_subworkers = loaded;
                restored = true;
            }
        }
        if !restored {
            if !self.can_use_range_requests {
                delete_record_file(&record_path);
            }
            initial_subworkers = self.build_subworkers();
        }

        self.subworkers = initial_subworkers.clone();
        let writer = Arc::new(FtpWriter::open(&output_path).map_err(|error| {
            if is_fatal_io(&error) {
                TaskError::new("磁盘空间不足")
            } else {
                TaskError::new("无法打开下载文件：{detail}").with_param("detail", error)
            }
        })?);
        if !restored && self.file_size > 0 {
            let _ = writer.truncate(self.file_size);
        }

        let cells: Vec<Arc<FtpCell>> = self
            .subworkers
            .iter()
            .cloned()
            .map(|subworker| Arc::new(FtpCell::new(subworker)))
            .collect();
        let shared = Arc::new(FtpShared {
            connection_info: connection_info.clone(),
            remote_path: self.remote_path.clone(),
            writer,
            subs: Mutex::new(cells.clone()),
            record_path: record_path.clone(),
            file_size: self.file_size,
            can_use_range_requests: self.can_use_range_requests,
            hooks: hooks.clone(),
            abort: Arc::new(AtomicBool::new(false)),
            stop_supervisor: Arc::new(AtomicBool::new(false)),
            active: AtomicUsize::new(0),
            handles: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
            accelerated: AtomicBool::new(false),
            speed_history: Mutex::new(Vec::new()),
            accel_check_time: Mutex::new(None),
            accel_initial_workers: AtomicUsize::new(0),
            accel_initial_speed: Mutex::new(0.0),
            max_reassign_size_kb: crate::engines::ghost::current_general_config().max_reassign_size,
            retry_delay: FTP_RETRY_DELAY,
        });

        if self.can_use_range_requests {
            let _ = write_record_file(&record_path, &shared.snapshot_subs());
        }

        let supervisor = start_supervisor(shared.clone());
        for cell in cells {
            shared.spawn_worker(cell);
        }

        while shared.active.load(Ordering::SeqCst) > 0 {
            if (hooks.cancelled)() {
                shared.abort.store(true, Ordering::SeqCst);
            }
            thread::sleep(Duration::from_millis(10));
        }
        shared.stop_supervisor.store(true, Ordering::SeqCst);
        let _ = supervisor.join();

        let mut worker_panicked = false;
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = shared.handles.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            if handle.join().is_err() {
                worker_panicked = true;
            }
        }

        let subworkers = shared.snapshot_subs();
        let total: i64 = subworkers.iter().map(|item| item.received_bytes).sum();
        let failures = std::mem::take(&mut *shared.failures.lock().unwrap());
        self.subworkers = subworkers;
        self.is_accelerated = shared.accelerated.load(Ordering::SeqCst);
        self.base.received_bytes = total.max(0) as u64;
        self.base.speed = 0;
        self.base.progress = if self.file_size > 0 {
            (total as f64 / self.file_size as f64) * 100.0
        } else {
            0.0
        };

        let cancelled = (hooks.cancelled)()
            || failures
                .iter()
                .any(|failure| matches!(failure, WorkerFailure::Cancelled));
        if cancelled {
            if self.can_use_range_requests {
                let _ = write_record_file(&record_path, &self.subworkers);
            }
            self.base.status = TaskStatus::Paused;
            self.base.speed = 0;
            self.base.error = None;
            return Ok(RunOutcome::Cancelled);
        }

        if !failures.is_empty() || worker_panicked {
            let error = if failures
                .iter()
                .any(|failure| matches!(failure, WorkerFailure::FatalIo))
            {
                TaskError::new("磁盘空间不足")
            } else if let Some(error) = failures.iter().find_map(|failure| match failure {
                WorkerFailure::Task(error) => Some(error.clone()),
                _ => None,
            }) {
                error
            } else if worker_panicked {
                TaskError::new("FTP 工作线程异常退出")
            } else {
                TaskError::new("FTP 错误：未知错误")
            };
            self.base.set_error(error.clone());
            return Err(error);
        }

        delete_record_file(&record_path);
        self.set_status(TaskStatus::Completed);
        Ok(RunOutcome::Completed)
    }
}

// ---------------------------------------------------------------------------
// 阻塞执行器：FtpWriter / FtpCell / supervisor / subworker
// ---------------------------------------------------------------------------

struct FtpWriter {
    file: Mutex<File>,
}

impl FtpWriter {
    fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)?;
        Ok(Self {
            file: Mutex::new(file),
        })
    }

    fn write_at(&self, offset: i64, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut file = self.file.lock().unwrap();
        file.seek(SeekFrom::Start(offset.max(0) as u64))?;
        file.write_all(data)
    }

    fn truncate(&self, size: i64) -> io::Result<()> {
        let file = self.file.lock().unwrap();
        file.set_len(size.max(0) as u64)
    }

    fn flush(&self) -> io::Result<()> {
        let mut file = self.file.lock().unwrap();
        file.flush()
    }
}

struct FtpCell {
    inner: Mutex<FtpSubworker>,
}

impl FtpCell {
    fn new(subworker: FtpSubworker) -> Self {
        Self {
            inner: Mutex::new(subworker),
        }
    }

    fn snapshot(&self) -> FtpSubworker {
        self.inner.lock().unwrap().clone()
    }

    fn position(&self) -> i64 {
        self.inner.lock().unwrap().position()
    }

    fn received(&self) -> i64 {
        self.inner.lock().unwrap().received_bytes
    }

    fn set_received(&self, value: i64) {
        self.inner.lock().unwrap().received_bytes = value;
    }

    fn add_received(&self, bytes: i64) {
        self.inner.lock().unwrap().received_bytes += bytes;
    }

    fn end(&self) -> i64 {
        self.inner.lock().unwrap().end
    }
}

#[derive(Debug)]
enum WorkerFailure {
    Cancelled,
    Aborted,
    FatalIo,
    Task(TaskError),
}

enum AttemptError {
    Cancelled,
    Aborted,
    Io(io::Error),
    Retry(String),
    Preserved(TaskError),
}

impl From<io::Error> for AttemptError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn op_error(error: FtpOpError) -> AttemptError {
    AttemptError::Retry(to_task_error(&error).to_string())
}

struct FtpShared {
    connection_info: FtpConnectionInfo,
    remote_path: String,
    writer: Arc<FtpWriter>,
    subs: Mutex<Vec<Arc<FtpCell>>>,
    record_path: PathBuf,
    file_size: i64,
    can_use_range_requests: bool,
    hooks: RunHooks,
    abort: Arc<AtomicBool>,
    stop_supervisor: Arc<AtomicBool>,
    active: AtomicUsize,
    handles: Mutex<Vec<JoinHandle<()>>>,
    failures: Mutex<Vec<WorkerFailure>>,
    accelerated: AtomicBool,
    speed_history: Mutex<Vec<f64>>,
    accel_check_time: Mutex<Option<Instant>>,
    accel_initial_workers: AtomicUsize,
    accel_initial_speed: Mutex<f64>,
    max_reassign_size_kb: i64,
    retry_delay: Duration,
}

struct ActiveGuard {
    shared: Arc<FtpShared>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.shared.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FtpShared {
    fn snapshot_subs(&self) -> Vec<FtpSubworker> {
        let cells: Vec<Arc<FtpCell>> = self.subs.lock().unwrap().clone();
        cells.iter().map(|cell| cell.snapshot()).collect()
    }

    fn received(&self) -> i64 {
        let cells: Vec<Arc<FtpCell>> = self.subs.lock().unwrap().clone();
        cells.iter().map(|cell| cell.received()).sum()
    }

    fn spawn_worker(self: &Arc<Self>, cell: Arc<FtpCell>) {
        if self.abort.load(Ordering::SeqCst) || self.stop_supervisor.load(Ordering::SeqCst) {
            return;
        }
        self.active.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::clone(self);
        let handle = thread::spawn(move || {
            let _guard = ActiveGuard {
                shared: Arc::clone(&shared),
            };
            if let Err(failure) = run_subworker(&shared, &cell) {
                match failure {
                    WorkerFailure::Aborted => {}
                    WorkerFailure::Cancelled => {
                        shared.abort.store(true, Ordering::SeqCst);
                        shared
                            .failures
                            .lock()
                            .unwrap()
                            .push(WorkerFailure::Cancelled);
                    }
                    other => {
                        shared.abort.store(true, Ordering::SeqCst);
                        shared.failures.lock().unwrap().push(other);
                    }
                }
            }
        });
        self.handles.lock().unwrap().push(handle);
    }
}

fn check_stop(shared: &FtpShared) -> Option<WorkerFailure> {
    if (shared.hooks.cancelled)() {
        return Some(WorkerFailure::Cancelled);
    }
    if shared.abort.load(Ordering::SeqCst) {
        return Some(WorkerFailure::Aborted);
    }
    None
}

fn sleep_retry(shared: &FtpShared, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if (shared.hooks.cancelled)() || shared.abort.load(Ordering::SeqCst) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

fn open_download(
    shared: &FtpShared,
    offset: Option<i64>,
) -> Result<(FtpSession, DataStream), FtpOpError> {
    let mut session = shared.connection_info.connect().map_err(FtpOpError::Task)?;
    let stream = session
        .download_stream(&shared.remote_path, offset)
        .map_err(|error| match error {
            FtpOpError::Task(error) => FtpOpError::Task(error),
            other => other,
        })?;
    Ok((session, stream))
}

fn run_subworker(shared: &Arc<FtpShared>, cell: &Arc<FtpCell>) -> Result<(), WorkerFailure> {
    if shared.can_use_range_requests && shared.file_size <= 0 {
        run_unknown_size_worker(shared, cell)
    } else if !shared.can_use_range_requests {
        run_single_stream_worker(shared, cell)
    } else {
        run_known_range_worker(shared, cell)
    }
}

fn run_unknown_size_worker(
    shared: &Arc<FtpShared>,
    cell: &Arc<FtpCell>,
) -> Result<(), WorkerFailure> {
    loop {
        if let Some(stop) = check_stop(shared) {
            return Err(stop);
        }
        let attempt: Result<(), AttemptError> = (|| {
            let (_session, mut stream) =
                open_download(shared, Some(cell.position())).map_err(op_error)?;
            let mut buffer = [0u8; 65536];
            loop {
                if (shared.hooks.cancelled)() {
                    return Err(AttemptError::Cancelled);
                }
                if shared.abort.load(Ordering::SeqCst) {
                    return Err(AttemptError::Aborted);
                }
                let count = stream.read(&mut buffer).map_err(AttemptError::Io)?;
                if count == 0 {
                    return Ok(());
                }
                let position = cell.position();
                shared
                    .writer
                    .write_at(position, &buffer[..count])
                    .map_err(AttemptError::Io)?;
                cell.add_received(count as i64);
                (shared.hooks.report_speed)(count as u64);
                (shared.hooks.wait_speed_limit)();
            }
        })();
        match attempt {
            Ok(()) => return Ok(()),
            Err(AttemptError::Cancelled) => return Err(WorkerFailure::Cancelled),
            Err(AttemptError::Aborted) => return Err(WorkerFailure::Aborted),
            Err(AttemptError::Io(error)) if is_fatal_io(&error) => {
                return Err(WorkerFailure::FatalIo)
            }
            Err(AttemptError::Preserved(error)) => return Err(WorkerFailure::Task(error)),
            Err(error) => {
                if let Some(stop) = check_stop(shared) {
                    return Err(stop);
                }
                let _ = error_detail(&error);
                if !sleep_retry(shared, shared.retry_delay) {
                    return Err(check_stop(shared).unwrap_or(WorkerFailure::Aborted));
                }
            }
        }
    }
}

fn run_single_stream_worker(
    shared: &Arc<FtpShared>,
    cell: &Arc<FtpCell>,
) -> Result<(), WorkerFailure> {
    loop {
        if let Some(stop) = check_stop(shared) {
            return Err(stop);
        }
        let attempt: Result<(), AttemptError> = (|| {
            let (_session, mut stream) = open_download(shared, None).map_err(op_error)?;
            shared.writer.truncate(0).map_err(AttemptError::Io)?;
            cell.set_received(0);
            let mut buffer = [0u8; 65536];
            loop {
                if (shared.hooks.cancelled)() {
                    return Err(AttemptError::Cancelled);
                }
                if shared.abort.load(Ordering::SeqCst) {
                    return Err(AttemptError::Aborted);
                }
                let count = stream.read(&mut buffer).map_err(AttemptError::Io)?;
                if count == 0 {
                    let received = cell.received();
                    shared.writer.truncate(received).map_err(AttemptError::Io)?;
                    return Ok(());
                }
                let position = cell.received();
                shared
                    .writer
                    .write_at(position, &buffer[..count])
                    .map_err(AttemptError::Io)?;
                cell.add_received(count as i64);
                (shared.hooks.report_speed)(count as u64);
                (shared.hooks.wait_speed_limit)();
            }
        })();
        match attempt {
            Ok(()) => return Ok(()),
            Err(AttemptError::Cancelled) => return Err(WorkerFailure::Cancelled),
            Err(AttemptError::Aborted) => return Err(WorkerFailure::Aborted),
            Err(AttemptError::Io(error)) if is_fatal_io(&error) => {
                return Err(WorkerFailure::FatalIo)
            }
            Err(AttemptError::Preserved(error)) => return Err(WorkerFailure::Task(error)),
            Err(error) => {
                if let Some(stop) = check_stop(shared) {
                    return Err(stop);
                }
                if let AttemptError::Io(ref io_error) = error {
                    if is_fatal_io(io_error) {
                        return Err(WorkerFailure::FatalIo);
                    }
                }
                let received = cell.received();
                if received > 0 {
                    let _ = shared.writer.truncate(received);
                    let detail = match &error {
                        AttemptError::Io(io_error) => io_error.to_string(),
                        AttemptError::Retry(detail) => detail.clone(),
                        _ => String::new(),
                    };
                    let detail = if detail.is_empty() {
                        "FTP 错误".to_string()
                    } else {
                        detail
                    };
                    let task_error = TaskError::new("连接已中断，已下载的内容已保留（{detail}）")
                        .with_param("detail", detail);
                    return Err(WorkerFailure::Task(task_error));
                }
                if !sleep_retry(shared, shared.retry_delay) {
                    return Err(check_stop(shared).unwrap_or(WorkerFailure::Aborted));
                }
            }
        }
    }
}

fn run_known_range_worker(
    shared: &Arc<FtpShared>,
    cell: &Arc<FtpCell>,
) -> Result<(), WorkerFailure> {
    while cell.position() <= cell.end() {
        if let Some(stop) = check_stop(shared) {
            return Err(stop);
        }
        let offset = cell.position();
        let attempt: Result<(), AttemptError> = (|| {
            let (_session, mut stream) = open_download(shared, Some(offset)).map_err(op_error)?;
            let mut buffer = [0u8; 65536];
            loop {
                if (shared.hooks.cancelled)() {
                    return Err(AttemptError::Cancelled);
                }
                if shared.abort.load(Ordering::SeqCst) {
                    return Err(AttemptError::Aborted);
                }
                let position = cell.position();
                let end = cell.end();
                let remaining = end - position + 1;
                if remaining <= 0 {
                    break;
                }
                let limit = remaining.min(65536) as usize;
                let count = stream
                    .read(&mut buffer[..limit])
                    .map_err(AttemptError::Io)?;
                if count == 0 {
                    return Err(AttemptError::Retry("FTP 数据流提前结束".to_string()));
                }
                // 读取期间可能发生慢分片再拆分，按最新 end 截断本次写入。
                let position_now = cell.position();
                let end_now = cell.end();
                let remaining_now = end_now - position_now + 1;
                if remaining_now <= 0 {
                    break;
                }
                let take = (count as i64).min(remaining_now) as usize;
                shared
                    .writer
                    .write_at(position_now, &buffer[..take])
                    .map_err(AttemptError::Io)?;
                cell.add_received(take as i64);
                (shared.hooks.report_speed)(take as u64);
                (shared.hooks.wait_speed_limit)();
            }
            Ok(())
        })();
        match attempt {
            Ok(()) => break,
            Err(AttemptError::Cancelled) => return Err(WorkerFailure::Cancelled),
            Err(AttemptError::Aborted) => return Err(WorkerFailure::Aborted),
            Err(AttemptError::Io(error)) if is_fatal_io(&error) => {
                return Err(WorkerFailure::FatalIo)
            }
            Err(AttemptError::Preserved(error)) => return Err(WorkerFailure::Task(error)),
            Err(error) => {
                if let Some(stop) = check_stop(shared) {
                    return Err(stop);
                }
                if let AttemptError::Io(ref io_error) = error {
                    if is_fatal_io(io_error) {
                        return Err(WorkerFailure::FatalIo);
                    }
                }
                let _ = error_detail(&error);
                if !sleep_retry(shared, shared.retry_delay) {
                    return Err(check_stop(shared).unwrap_or(WorkerFailure::Aborted));
                }
            }
        }
    }

    let snapshot = cell.snapshot();
    if snapshot.position() > snapshot.end {
        let expected = snapshot.end - snapshot.start + 1;
        if expected > 0 {
            cell.set_received(expected);
        }
    }
    reassign_subworker(shared);
    Ok(())
}

fn error_detail(error: &AttemptError) -> String {
    match error {
        AttemptError::Cancelled => "cancelled".to_string(),
        AttemptError::Aborted => "aborted".to_string(),
        AttemptError::Io(error) => error.to_string(),
        AttemptError::Retry(detail) => detail.clone(),
        AttemptError::Preserved(error) => error.to_string(),
    }
}

fn reassign_subworker(shared: &Arc<FtpShared>) {
    if !shared.can_use_range_requests || shared.file_size <= 0 {
        return;
    }
    if (shared.hooks.cancelled)()
        || shared.abort.load(Ordering::SeqCst)
        || shared.stop_supervisor.load(Ordering::SeqCst)
    {
        return;
    }

    let new_cell = {
        let mut subs = shared.subs.lock().unwrap();
        if subs.is_empty() {
            return;
        }
        let mut slowest_index = 0usize;
        let mut slowest_remaining = i64::MIN;
        for (index, cell) in subs.iter().enumerate() {
            let subworker = cell.inner.lock().unwrap();
            let remaining = subworker.end.saturating_sub(subworker.position()).saturating_add(1);
            if remaining > slowest_remaining {
                slowest_remaining = remaining;
                slowest_index = index;
            }
        }
        if slowest_remaining < shared.max_reassign_size_kb * 1024 {
            return;
        }
        let base = slowest_remaining / 2;
        let remainder = slowest_remaining % 2;
        let (new_start, old_end) = {
            let mut slowest = subs[slowest_index].inner.lock().unwrap();
            let old_end = slowest.end;
            slowest.end = slowest.position() + base + remainder - 1;
            (slowest.end + 1, old_end)
        };
        let index = subs.len();
        let cell = Arc::new(FtpCell::new(FtpSubworker::new(index, new_start, old_end)));
        subs.insert(slowest_index + 1, cell.clone());
        cell
    };
    shared.spawn_worker(new_cell);
}

fn auto_speed_up(shared: &Arc<FtpShared>, speed: u64) {
    if shared.accelerated.load(Ordering::SeqCst) {
        return;
    }
    {
        let mut history = shared.speed_history.lock().unwrap();
        history.push(speed as f64);
        if history.len() > 5 {
            history.remove(0);
        }
        if history.len() < 5 {
            return;
        }
        let average = history.iter().sum::<f64>() / history.len() as f64;
        if average == 0.0 {
            return;
        }
        let max_deviation = history
            .iter()
            .map(|value| (value - average).abs() / average)
            .fold(0.0_f64, f64::max);
        if max_deviation > 0.15 {
            return;
        }

        let mut check_time = shared.accel_check_time.lock().unwrap();
        if check_time.is_none() {
            shared
                .accel_initial_workers
                .store(shared.subs.lock().unwrap().len(), Ordering::SeqCst);
            *shared.accel_initial_speed.lock().unwrap() = average;
            *check_time = Some(Instant::now());
            drop(check_time);
            for _ in 0..4 {
                reassign_subworker(shared);
            }
            return;
        }
        let started = check_time.unwrap();
        if started.elapsed().as_secs_f64() <= 5.0 {
            return;
        }
        drop(check_time);
        let initial_workers = shared.accel_initial_workers.load(Ordering::SeqCst);
        let initial_speed = *shared.accel_initial_speed.lock().unwrap();
        if initial_workers == 0 || initial_speed == 0.0 {
            *shared.accel_check_time.lock().unwrap() = None;
            return;
        }
        let current_workers = shared.subs.lock().unwrap().len();
        let worker_ratio =
            (current_workers as f64 - initial_workers as f64) / initial_workers as f64;
        let speed_ratio = (average - initial_speed) / initial_speed;
        if speed_ratio < 0.8 * worker_ratio {
            shared.accelerated.store(true, Ordering::SeqCst);
        } else {
            *shared.accel_check_time.lock().unwrap() = None;
        }
    }
}

fn start_supervisor(shared: Arc<FtpShared>) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut last_received = 0i64;
        loop {
            if shared.stop_supervisor.load(Ordering::SeqCst) {
                break;
            }
            if shared.can_use_range_requests {
                let _ = shared.writer.flush();
                let snapshot = shared.snapshot_subs();
                let _ = write_record_file(&shared.record_path, &snapshot);
            }
            let received = shared.received();
            let speed = (received - last_received).max(0) as u64;
            last_received = received;
            let progress = if shared.file_size > 0 {
                (received as f64 / shared.file_size as f64) * 100.0
            } else {
                0.0
            };
            (shared.hooks.progress)(received.max(0) as u64, speed, progress);
            auto_speed_up(&shared, speed);

            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if shared.stop_supervisor.load(Ordering::SeqCst) {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                thread::sleep((deadline - now).min(Duration::from_millis(25)));
            }
        }
        let _ = shared.writer.flush();
    })
}

// ---------------------------------------------------------------------------
// FtpTask / FtpParser（对应 task.py / pack.py）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FtpTask {
    pub task: Task,
    pub connection_info: FtpConnectionInfo,
    pub source_type: String,
    pub files: Vec<FtpFile>,
    pub steps: Vec<FtpStep>,
}

impl FtpTask {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: impl Into<String>,
        url: impl Into<String>,
        output_folder: PathBuf,
        connection_info: FtpConnectionInfo,
        source_type: impl Into<String>,
        files: Vec<FtpFile>,
        can_use_range_requests: bool,
        subworker_count: u16,
    ) -> Self {
        let mut task = Task::new(name, url, "ftp");
        task.output_folder = output_folder;
        task.file_size = files.iter().map(|file| file.size.max(0) as u64).sum();
        let steps = files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                FtpStep::new(
                    index as i32 + 1,
                    file.index,
                    file.remote_path.clone(),
                    file.size,
                    can_use_range_requests,
                    subworker_count,
                )
            })
            .collect();
        let mut model = Self {
            task,
            connection_info,
            source_type: source_type.into(),
            files,
            steps,
        };
        model.sync_base();
        model.update_status();
        model
    }

    pub fn count_selected(&self) -> usize {
        self.files.iter().filter(|file| file.selected).count()
    }

    pub fn selected_indexes(&self) -> HashSet<i32> {
        self.files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.index)
            .collect()
    }

    pub fn is_step_selected(&self, step: &FtpStep, selected: &HashSet<i32>) -> bool {
        selected.contains(&step.file_index)
    }

    pub fn sync_base(&mut self) {
        self.task.files = Some(self.files.iter().map(FtpFile::to_task_file).collect());
        let output_paths: Vec<PathBuf> = self
            .steps
            .iter()
            .map(|step| self.task.to_file_path(Some(step.file_index)))
            .collect();
        for (step, output_path) in self.steps.iter_mut().zip(output_paths) {
            step.task_output_path = output_path.clone();
            step.base.file_index = Some(step.file_index);
            step.base.can_pause = step.can_use_range_requests;
            step.base.output_path = output_path.to_string_lossy().to_string();
        }
        self.task.steps = self.steps.iter().map(|step| step.base.clone()).collect();
    }

    pub fn update_status(&mut self) -> TaskStatus {
        self.sync_base();
        let status = self.task.update_status();
        if let Some(task_files) = self.task.files.as_ref() {
            for (file, task_file) in self.files.iter_mut().zip(task_files.iter()) {
                file.selected = task_file.selected;
                file.downloaded_bytes = task_file.downloaded_bytes;
                file.completed = task_file.completed;
            }
        }
        status
    }

    pub fn set_selection(&mut self, selected_indexes: &[i32]) -> TaskStatus {
        let selected: HashSet<i32> = selected_indexes.iter().copied().collect();
        let mut total = 0u64;
        for file in &mut self.files {
            file.selected = selected.contains(&file.index);
            if file.selected {
                total += file.size.max(0) as u64;
            }
        }
        self.task.file_size = total;
        self.update_status()
    }

    pub fn set_status(&mut self, status: TaskStatus) -> TaskStatus {
        let selected = self.selected_indexes();
        let selected_steps: Vec<usize> = self
            .steps
            .iter()
            .enumerate()
            .filter(|(_, step)| selected.contains(&step.file_index))
            .map(|(index, _)| index)
            .collect();
        if selected_steps.is_empty() {
            self.task.status = status;
            return status;
        }
        for index in selected_steps {
            let step = &mut self.steps[index];
            if step.base.status == TaskStatus::Completed {
                continue;
            }
            if matches!(status, TaskStatus::Waiting | TaskStatus::Running)
                && step.base.status == TaskStatus::Failed
            {
                step.base.status = TaskStatus::Waiting;
                step.base.progress = 0.0;
                step.base.received_bytes = 0;
                step.base.speed = 0;
                step.base.error = None;
            }
            step.base.status = status;
            step.base.speed = 0;
            if status == TaskStatus::Completed {
                step.base.progress = 100.0;
                step.base.error = None;
            } else if matches!(status, TaskStatus::Waiting | TaskStatus::Paused) {
                step.base.error = None;
            }
        }
        self.update_status()
    }

    pub fn reset(&mut self) -> TaskStatus {
        self.task.completed_at = 0;
        self.task.should_seed = true;
        self.task.checksums.clear();
        for file in &mut self.files {
            file.downloaded_bytes = 0;
            file.completed = false;
        }
        for step in &mut self.steps {
            step.base.reset();
            step.subworkers.clear();
            step.is_accelerated = false;
        }
        self.update_status()
    }

    pub fn pending_steps(&self) -> Vec<usize> {
        if self.task.status != TaskStatus::Running {
            return Vec::new();
        }
        let selected = self.selected_indexes();
        let mut indexes: Vec<usize> = self
            .steps
            .iter()
            .enumerate()
            .filter(|(_, step)| selected.contains(&step.file_index))
            .filter(|(_, step)| step.base.status != TaskStatus::Completed)
            .map(|(index, _)| index)
            .collect();
        indexes.sort_by_key(|index| self.steps[*index].base.step_index);
        indexes
    }

    pub fn set_options(&mut self, output_folder: Option<&Path>, category: Option<Option<String>>) {
        if let Some(folder) = output_folder {
            self.task.output_folder = folder.to_path_buf();
        }
        if let Some(value) = category {
            self.task.category = value;
        }
        self.sync_base();
        self.update_status();
    }

    /// 任务名覆盖（应用侧新建任务时填写的文件名）：同步各步骤输出路径。
    pub fn set_name(&mut self, name: &str) {
        self.task.set_name(name);
        self.sync_base();
        self.update_status();
    }

    pub fn to_file_path(&self, file_index: Option<i32>) -> PathBuf {
        self.task.to_file_path(file_index)
    }

    pub fn is_output_folder(&self) -> bool {
        self.task.is_output_folder()
    }

    pub fn to_display_path(&self, file: &FtpFile) -> String {
        file.relative_path.clone()
    }

    pub fn current_snapshot(&self) -> (f64, u64, u64) {
        self.task.current_snapshot()
    }

    pub fn placeholder_paths(&self) -> Vec<PathBuf> {
        self.task.placeholder_paths()
    }

    pub fn delete_files(&mut self) {
        self.sync_base();
        self.task.delete_files();
    }

    pub fn delete_placeholders(&mut self) {
        self.sync_base();
        self.task.delete_placeholders();
    }

    /// 对应通用 `Task.run` 的待执行步骤循环。
    pub fn run(&mut self, hooks: RunHooks) -> Result<RunOutcome, TaskError> {
        let pending = self.pending_steps();
        for index in pending {
            let output_path = self.steps[index].output_path();
            if let Some(parent) = output_path.parent() {
                if !parent.as_os_str().is_empty() {
                    if let Err(error) = fs::create_dir_all(parent) {
                        let task_error = TaskError::new("无法创建下载目录：{detail}")
                            .with_param("detail", error);
                        self.steps[index].base.set_error(task_error.clone());
                        self.update_status();
                        return Err(task_error);
                    }
                }
            }
            let connection_info = self.connection_info.clone();
            let outcome = self.steps[index].run(hooks.clone(), &connection_info);
            match outcome {
                Ok(RunOutcome::Completed) => {
                    self.update_status();
                }
                Ok(RunOutcome::Cancelled) => {
                    self.update_status();
                    return Ok(RunOutcome::Cancelled);
                }
                Err(error) => {
                    if self.steps[index].base.error.is_none() {
                        self.steps[index].base.set_error(error.clone());
                    }
                    self.update_status();
                    return Err(error);
                }
            }
        }
        let status = self.update_status();
        if status == TaskStatus::Completed {
            delete_record_file(&self.task.part_path());
        }
        Ok(RunOutcome::Completed)
    }
}

/// 对应 `pack.py::FtpParser`，priority = 95。
#[derive(Clone, Debug, Default)]
pub struct FtpParser {
    pub timeouts: FtpTimeouts,
}

impl FtpParser {
    pub const PRIORITY: i32 = 95;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeouts(timeouts: FtpTimeouts) -> Self {
        Self { timeouts }
    }

    pub fn match_options(&self, options: &TaskOptions) -> bool {
        matches!(to_scheme(&options.url).as_str(), "ftp" | "ftps")
    }

    pub fn parse(&self, options: &TaskOptions) -> Result<FtpTask, TaskError> {
        let url = options.url.trim();
        let parsed = Url::parse(url).map_err(|error| {
            TaskError::new("FTP 错误：{detail}").with_param("detail", error.to_string())
        })?;
        let scheme = parsed.scheme().to_ascii_lowercase();

        let path_text = {
            let raw_path = percent_decode_bytes(if parsed.path().is_empty() {
                "/"
            } else {
                parsed.path()
            });
            match String::from_utf8(raw_path.clone()) {
                Ok(text) => text,
                Err(_) => encoding_rs::GBK.decode(&raw_path).0.into_owned(),
            }
        };
        let is_folder = path_text.ends_with('/');
        let source_path = normalize_posix_path(&path_text);

        let username = if parsed.username().is_empty() {
            "anonymous".to_string()
        } else {
            url_decode_lossy(parsed.username())
        };
        let password = match parsed.password() {
            Some(password) => url_decode_lossy(password),
            None => {
                if parsed.username().is_empty() {
                    "anon@".to_string()
                } else {
                    String::new()
                }
            }
        };
        let port = parsed.port().unwrap_or(FTP_DEFAULT_PORT);
        let has_port = parsed.port().is_some();
        let host = parsed.host_str().unwrap_or("").to_string();

        let mut connection_info = FtpConnectionInfo {
            scheme,
            host,
            port,
            username,
            password,
            source_path: source_path.clone(),
            has_port,
            encoding: FtpEncoding::Utf8,
            verify_ssl: false,
            timeouts: self.timeouts,
        };

        for encoding in [FtpEncoding::Utf8, FtpEncoding::Gb18030] {
            connection_info.encoding = encoding;
            let mut session = connection_info.connect()?;
            let result = (|| -> Result<(String, Vec<FtpFile>, bool), FtpOpError> {
                let (source_type, source_size) = probe_path(&mut session, &source_path, is_folder)?;
                let files = if source_type == "file" {
                    let name = posix_basename(&source_path);
                    let relative_path = if name.is_empty() {
                        "ftp_file".to_string()
                    } else {
                        name
                    };
                    vec![FtpFile::new(0, &source_path, relative_path, source_size)]
                } else {
                    let listed = list_recursive(&mut session, &source_path)?;
                    let mut files = Vec::new();
                    for (remote_path, size) in listed {
                        let relative_path = relative_to_source(&source_path, &remote_path);
                        files.push(FtpFile::new(
                            files.len() as i32,
                            remote_path,
                            relative_path,
                            size,
                        ));
                    }
                    if files.is_empty() {
                        return Err(FtpOpError::Task(TaskError::new(
                            "该 FTP 目录中没有可下载的普通文件",
                        )));
                    }
                    files
                };

                // REST 1 会留存偏移状态，必须放在 LIST 之后再探测，避免影响目录列表。
                let can_use_range_requests = probe_rest(&mut session);
                session.quit_ignore();
                Ok((source_type.to_string(), files, can_use_range_requests))
            })();

            match result {
                Ok((source_type, files, can_use_range_requests)) => {
                    let name = if files.len() == 1 {
                        let basename = posix_basename(&files[0].relative_path);
                        to_safe_filename(&basename, "ftp_download", 200)
                    } else {
                        let source_name = posix_basename(&source_path);
                        let candidate = if source_name.is_empty() {
                            connection_info.host.as_str()
                        } else {
                            source_name.as_str()
                        };
                        to_safe_filename(candidate, "ftp_download", 200)
                    };
                    return Ok(FtpTask::new(
                        name,
                        url,
                        options.output_folder.clone(),
                        connection_info,
                        source_type,
                        files,
                        can_use_range_requests,
                        options.subworker_count,
                    ));
                }
                Err(error) => {
                    if encoding == FtpEncoding::Utf8
                        && (error.is_encoding()
                            || (!source_path.is_ascii() && error.status() == Some(550)))
                    {
                        continue;
                    }
                    return Err(to_task_error(&error));
                }
            }
        }
        Err(TaskError::new("FTP 错误：无法确定链接编码"))
    }
}

#[cfg(test)]
#[path = "ftp_tests.rs"]
mod tests;

#[cfg(test)]
pub(crate) use tests::{
    files_map as test_files_map, FtpServerConfig as TestFtpServerConfig, TestFtpServer,
};
