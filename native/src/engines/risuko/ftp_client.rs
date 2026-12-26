//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/ftp/client.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：tokio TcpStream/tokio-rustls → std TcpStream + rustls `StreamOwned`；读写超时防止永久阻塞；
//! 保留被动/EPSV/PASV、MLSD 所需 REST/SIZE/MDTM、数据流 API 与错误语义。

use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

const MAX_REPLY_LINE_BYTES: usize = 8 * 1024;
const MAX_REPLY_LINES: usize = 128;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const IO_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Passive,
    ExtendedPassive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Response {
    pub code: u16,
    pub body: Vec<u8>,
}

impl Response {
    #[cfg(test)]
    pub fn new(code: u16, body: Vec<u8>) -> Self {
        Self { code, body }
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).trim().to_string()
    }
}

impl fmt::Display for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.text())
    }
}

#[derive(Debug)]
pub(crate) enum FtpError {
    UnexpectedResponse(Response),
    ConnectionError(io::Error),
    BadResponse,
    SecureError(String),
    InvalidAddress(String),
    DataConnectionAlreadyOpen,
}

impl std::fmt::Display for FtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FtpError::UnexpectedResponse(r) => write!(f, "Unexpected response: {r}"),
            FtpError::ConnectionError(e) => write!(f, "Connection error: {e}"),
            FtpError::BadResponse => write!(f, "Bad response"),
            FtpError::SecureError(e) => write!(f, "Secure error: {e}"),
            FtpError::InvalidAddress(e) => write!(f, "Invalid address: {e}"),
            FtpError::DataConnectionAlreadyOpen => write!(f, "Data connection already open"),
        }
    }
}

impl std::error::Error for FtpError {}

impl From<io::Error> for FtpError {
    fn from(e: io::Error) -> Self {
        FtpError::ConnectionError(e)
    }
}

pub(crate) type FtpResult<T> = Result<T, FtpError>;

enum InnerStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl InnerStream {
    fn peer_ip(&self) -> Option<IpAddr> {
        match self {
            Self::Plain(s) => s.peer_addr().ok().map(|a| a.ip()),
            Self::Tls(s) => s.get_ref().peer_addr().ok().map(|a| a.ip()),
        }
    }
}

impl Read for InnerStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for InnerStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

#[derive(Debug)]
struct NoVerifier;

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn tls_config(insecure: bool) -> Arc<ClientConfig> {
    let builder = if insecure {
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifier))
    } else {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        ClientConfig::builder().with_root_certificates(roots)
    };
    Arc::new(builder.with_no_client_auth())
}

fn server_name_for(domain: &str) -> FtpResult<ServerName<'static>> {
    ServerName::try_from(domain.to_string())
        .map_err(|e| FtpError::SecureError(format!("invalid TLS server name '{domain}': {e}")))
}

fn wrap_tls(tcp: TcpStream, domain: &str, config: Arc<ClientConfig>) -> FtpResult<InnerStream> {
    let server_name = server_name_for(domain)?;
    let conn = ClientConnection::new(config, server_name)
        .map_err(|e| FtpError::SecureError(e.to_string()))?;
    Ok(InnerStream::Tls(Box::new(StreamOwned::new(conn, tcp))))
}

#[derive(Clone)]
struct TlsState {
    config: Arc<ClientConfig>,
    domain: String,
}

pub(crate) struct FtpClient {
    reader: BufReader<InnerStream>,
    tls: Option<TlsState>,
    mode: Mode,
    nat_workaround: bool,
    data_open: bool,
    connect_timeout: Duration,
    io_timeout: Duration,
    socks: Option<SocksProxy>,
    passive_builder: Option<PassiveStreamBuilder>,
}

type PassiveStreamBuilder = Arc<dyn Fn(SocketAddr) -> FtpResult<TcpStream> + Send + Sync>;

pub(crate) struct DataStream {
    stream: Option<InnerStream>,
}

impl Read for DataStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.stream.as_mut() {
            Some(s) => s.read(buf),
            None => Ok(0),
        }
    }
}

impl Write for DataStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.stream.as_mut() {
            Some(s) => s.write(buf),
            None => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "data stream closed",
            )),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.stream.as_mut() {
            Some(s) => s.flush(),
            None => Ok(()),
        }
    }
}

fn tcp_connect(
    addr: &str,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> io::Result<TcpStream> {
    let mut last_err = None;
    let addrs = addr.to_socket_addrs()?;
    for sock in addrs {
        match TcpStream::connect_timeout(&sock, connect_timeout) {
            Ok(s) => {
                let _ = s.set_read_timeout(Some(io_timeout));
                let _ = s.set_write_timeout(Some(io_timeout));
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "FTP address did not resolve",
        )
    }))
}

/// Ghost FTP `socks_host`/`socks_port`/`socks_version` 阻塞版桥接。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SocksProxy {
    pub version: u8,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl SocksProxy {
    /// 解析上游配置里的 `socks4|socks4a|socks5|socks5h://[user:pass@]host:port`。
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let parsed = url::Url::parse(url.trim()).ok()?;
        let version = match parsed.scheme().to_ascii_lowercase().as_str() {
            "socks4" | "socks4a" => 4,
            "socks5" | "socks5h" => 5,
            _ => return None,
        };
        let host = parsed.host_str()?.to_string();
        let port = parsed.port()?;
        let username = if parsed.username().is_empty() && parsed.password().is_none() {
            None
        } else {
            Some(percent_decode(parsed.username()))
        };
        let password = parsed.password().map(percent_decode);
        Some(Self {
            version,
            host,
            port,
            username,
            password,
        })
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn socks_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Other, message.into())
}

fn split_host_port(addr: &str) -> io::Result<(String, u16)> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        return Ok((sock.ip().to_string(), sock.port()));
    }
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or_else(|| socks_error("SOCKS target address missing port"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port: u16 = port
        .parse()
        .map_err(|_| socks_error("SOCKS target port invalid"))?;
    Ok((host.to_string(), port))
}

pub(crate) fn tcp_connect_via_socks(
    addr: &str,
    proxy: &SocksProxy,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> io::Result<TcpStream> {
    let proxy_addr = format!("{}:{}", proxy.host, proxy.port);
    let mut stream = tcp_connect(&proxy_addr, connect_timeout, io_timeout)?;
    let (host, port) = split_host_port(addr)?;
    if proxy.version == 4 {
        let mut request = Vec::with_capacity(16 + host.len());
        request.push(4);
        request.push(1);
        request.extend_from_slice(&port.to_be_bytes());
        match host.parse::<Ipv4Addr>() {
            Ok(ip) => request.extend_from_slice(&ip.octets()),
            Err(_) => {
                // socks4a：0.0.0.x + 空 userid + 以 NUL 结尾的主机名。
                request.extend_from_slice(&[0, 0, 0, 1]);
                request.push(0);
                request.extend_from_slice(host.as_bytes());
                request.push(0);
                stream.write_all(&request)?;
                stream.flush()?;
                let mut reply = [0u8; 8];
                stream.read_exact(&mut reply)?;
                if reply[1] != 90 {
                    return Err(socks_error(format!("SOCKS4 连接失败（{}）", reply[1])));
                }
                return Ok(stream);
            }
        }
        request.push(0);
        stream.write_all(&request)?;
        stream.flush()?;
        let mut reply = [0u8; 8];
        stream.read_exact(&mut reply)?;
        if reply[1] != 90 {
            return Err(socks_error(format!("SOCKS4 连接失败（{}）", reply[1])));
        }
        return Ok(stream);
    }

    let has_auth = proxy.username.is_some() || proxy.password.is_some();
    let greeting: &[u8] = if has_auth { &[5, 2, 0, 2] } else { &[5, 1, 0] };
    stream.write_all(greeting)?;
    stream.flush()?;
    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice)?;
    if choice[0] != 5 {
        return Err(socks_error("SOCKS5 代理协议版本不符"));
    }
    match choice[1] {
        0 => {}
        2 => {
            let username = proxy
                .username
                .clone()
                .ok_or_else(|| socks_error("SOCKS5 代理要求认证"))?;
            let password = proxy.password.clone().unwrap_or_default();
            if username.len() > 255 || password.len() > 255 {
                return Err(socks_error("SOCKS5 用户名或密码过长"));
            }
            let mut auth = Vec::with_capacity(3 + username.len() + password.len());
            auth.push(1);
            auth.push(username.len() as u8);
            auth.extend_from_slice(username.as_bytes());
            auth.push(password.len() as u8);
            auth.extend_from_slice(password.as_bytes());
            stream.write_all(&auth)?;
            stream.flush()?;
            let mut reply = [0u8; 2];
            stream.read_exact(&mut reply)?;
            if reply[1] != 0 {
                return Err(socks_error("SOCKS5 代理认证失败"));
            }
        }
        _ => return Err(socks_error("SOCKS5 代理不接受认证方式")),
    }
    let mut request = Vec::with_capacity(7 + host.len());
    request.extend_from_slice(&[5, 1, 0]);
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            request.push(1);
            request.extend_from_slice(&ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(4);
            request.extend_from_slice(&ip.octets());
        }
        Err(_) => {
            if host.len() > 255 {
                return Err(socks_error("SOCKS5 目标域名过长"));
            }
            request.push(3);
            request.push(host.len() as u8);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request)?;
    stream.flush()?;
    let mut head = [0u8; 4];
    stream.read_exact(&mut head)?;
    if head[0] != 5 {
        return Err(socks_error("SOCKS5 代理响应版本不符"));
    }
    if head[1] != 0 {
        return Err(socks_error(format!("SOCKS5 连接失败（{}）", head[1])));
    }
    let addr_len = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len)?;
            len[0] as usize
        }
        _ => return Err(socks_error("SOCKS5 代理响应地址类型无效")),
    };
    let mut skip = vec![0u8; addr_len + 2];
    stream.read_exact(&mut skip)?;
    Ok(stream)
}

fn check_clean_arg(arg: &str) -> FtpResult<()> {
    check_clean_line(arg.as_bytes())
}

fn check_clean_line(line: &[u8]) -> FtpResult<()> {
    if line.iter().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        return Err(FtpError::InvalidAddress(
            "FTP command argument contains control characters".into(),
        ));
    }
    Ok(())
}

impl FtpClient {
    pub(crate) fn connect(addr: &str) -> FtpResult<Self> {
        Self::connect_with_timeouts(addr, CONNECT_TIMEOUT, IO_TIMEOUT)
    }

    pub(crate) fn connect_with_timeouts(
        addr: &str,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> FtpResult<Self> {
        let tcp = tcp_connect(addr, connect_timeout, io_timeout)?;
        Self::connect_with_stream_timeouts(tcp, connect_timeout, io_timeout)
    }

    pub(crate) fn connect_with_stream(tcp: TcpStream) -> FtpResult<Self> {
        Self::connect_with_stream_timeouts(tcp, CONNECT_TIMEOUT, IO_TIMEOUT)
    }

    pub(crate) fn connect_with_stream_and_timeouts(
        tcp: TcpStream,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> FtpResult<Self> {
        Self::connect_with_stream_timeouts(tcp, connect_timeout, io_timeout)
    }

    pub(crate) fn set_socks_proxy(&mut self, proxy: Option<SocksProxy>) {
        self.socks = proxy;
    }

    /// 阻塞版 `passive_stream_builder`：FTP/FTPS 数据连接经调用方提供的桥接拨号。
    pub(crate) fn set_passive_stream_builder<F>(&mut self, builder: F)
    where
        F: Fn(SocketAddr) -> FtpResult<TcpStream> + Send + Sync + 'static,
    {
        self.passive_builder = Some(Arc::new(builder));
    }

    fn connect_with_stream_timeouts(
        tcp: TcpStream,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> FtpResult<Self> {
        let mut client = Self {
            reader: BufReader::new(InnerStream::Plain(tcp)),
            tls: None,
            mode: Mode::Passive,
            nat_workaround: false,
            data_open: false,
            connect_timeout,
            io_timeout,
            socks: None,
            passive_builder: None,
        };
        client.expect_reply(&[220])?;
        Ok(client)
    }

    pub(crate) fn connect_secure_implicit(
        addr: &str,
        domain: &str,
        insecure: bool,
    ) -> FtpResult<Self> {
        Self::connect_secure_implicit_with_timeouts(
            addr,
            domain,
            insecure,
            CONNECT_TIMEOUT,
            IO_TIMEOUT,
        )
    }

    pub(crate) fn connect_secure_implicit_with_timeouts(
        addr: &str,
        domain: &str,
        insecure: bool,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> FtpResult<Self> {
        let tcp = tcp_connect(addr, connect_timeout, io_timeout)?;
        Self::connect_secure_implicit_with_stream_timeouts(
            tcp,
            domain,
            insecure,
            connect_timeout,
            io_timeout,
        )
    }

    pub(crate) fn connect_secure_implicit_with_stream_timeouts(
        tcp: TcpStream,
        domain: &str,
        insecure: bool,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> FtpResult<Self> {
        let config = tls_config(insecure);
        let tls_stream = wrap_tls(tcp, domain, config.clone())?;
        let mut client = Self {
            reader: BufReader::new(tls_stream),
            tls: Some(TlsState {
                config,
                domain: domain.to_string(),
            }),
            mode: Mode::Passive,
            nat_workaround: false,
            data_open: false,
            connect_timeout,
            io_timeout,
            socks: None,
            passive_builder: None,
        };
        client.expect_reply(&[220])?;
        client.command("PBSZ 0", &[200])?;
        client.command("PROT P", &[200])?;
        Ok(client)
    }

    pub(crate) fn into_secure(mut self, domain: &str, insecure: bool) -> FtpResult<Self> {
        let config = tls_config(insecure);
        let _ = server_name_for(domain)?;
        self.command("AUTH TLS", &[234])?;
        let inner = self.reader.into_inner();
        let tcp = match inner {
            InnerStream::Plain(tcp) => tcp,
            InnerStream::Tls(_) => {
                return Err(FtpError::SecureError("connection already secured".into()));
            }
        };
        let tls_stream = wrap_tls(tcp, domain, config.clone())?;
        self.reader = BufReader::new(tls_stream);
        self.tls = Some(TlsState {
            config,
            domain: domain.to_string(),
        });
        self.command("PBSZ 0", &[200])?;
        self.command("PROT P", &[200])?;
        Ok(self)
    }

    pub(crate) fn set_passive_nat_workaround(&mut self, enable: bool) {
        self.nat_workaround = enable;
    }

    pub(crate) fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    pub(crate) fn login(&mut self, user: &str, password: &str) -> FtpResult<()> {
        self.login_bytes(user.as_bytes(), password.as_bytes())
    }

    pub(crate) fn login_bytes(&mut self, user: &[u8], password: &[u8]) -> FtpResult<()> {
        check_clean_line(user)?;
        check_clean_line(password)?;
        let mut user_line = b"USER ".to_vec();
        user_line.extend_from_slice(user);
        let resp = self.send_raw_line(&user_line)?;
        match resp.code {
            230 => Ok(()),
            331 => {
                let mut pass_line = b"PASS ".to_vec();
                pass_line.extend_from_slice(password);
                let resp = self.send_raw_line(&pass_line)?;
                if resp.code == 230 {
                    Ok(())
                } else {
                    Err(FtpError::UnexpectedResponse(resp))
                }
            }
            _ => Err(FtpError::UnexpectedResponse(resp)),
        }
    }

    pub(crate) fn binary_mode(&mut self) -> FtpResult<()> {
        self.command("TYPE I", &[200])?;
        Ok(())
    }

    pub(crate) fn size(&mut self, path: &str) -> FtpResult<u64> {
        check_clean_arg(path)?;
        let resp = self.command(&format!("SIZE {path}"), &[213])?;
        let text = resp.text();
        let raw = text.strip_prefix("213").unwrap_or(&text).trim();
        raw.split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or(FtpError::BadResponse)
    }

    pub(crate) fn mdtm(&mut self, path: &str) -> FtpResult<i64> {
        check_clean_arg(path)?;
        let resp = self.command(&format!("MDTM {path}"), &[213])?;
        parse_mdtm_timestamp(&resp.text())
    }

    pub(crate) fn resume_transfer(&mut self, offset: u64) -> FtpResult<()> {
        self.command(&format!("REST {offset}"), &[350])?;
        Ok(())
    }

    pub(crate) fn retr_as_stream(&mut self, path: &str) -> FtpResult<DataStream> {
        check_clean_arg(path)?;
        self.open_data_transfer(&format!("RETR {path}"))
    }

    pub(crate) fn put_with_stream(&mut self, path: &str) -> FtpResult<DataStream> {
        check_clean_arg(path)?;
        self.open_data_transfer(&format!("STOR {path}"))
    }

    pub(crate) fn finish_stream(&mut self, mut data: DataStream) -> FtpResult<()> {
        if let Some(mut stream) = data.stream.take() {
            let _ = stream.flush();
            drop(stream);
        }
        self.data_open = false;
        self.expect_reply(&[226, 250])?;
        Ok(())
    }

    pub(crate) fn mkdir(&mut self, path: &str) -> FtpResult<()> {
        check_clean_arg(path)?;
        self.command(&format!("MKD {path}"), &[257])?;
        Ok(())
    }

    pub(crate) fn rm(&mut self, path: &str) -> FtpResult<()> {
        check_clean_arg(path)?;
        self.command(&format!("DELE {path}"), &[250])?;
        Ok(())
    }

    pub(crate) fn rename(&mut self, from: &str, to: &str) -> FtpResult<()> {
        check_clean_arg(from)?;
        check_clean_arg(to)?;
        self.command(&format!("RNFR {from}"), &[350])?;
        self.command(&format!("RNTO {to}"), &[250])?;
        Ok(())
    }

    pub(crate) fn pwd(&mut self) -> FtpResult<String> {
        let resp = self.command("PWD", &[257])?;
        let text = resp.text();
        if let Some(start) = text.find('"') {
            if let Some(end) = text[start + 1..].find('"') {
                return Ok(text[start + 1..start + 1 + end].to_string());
            }
        }
        Ok(text)
    }

    pub(crate) fn quit(&mut self) -> FtpResult<()> {
        self.command("QUIT", &[221])?;
        Ok(())
    }

    fn open_data_transfer(&mut self, cmd: &str) -> FtpResult<DataStream> {
        // 既有 Risuko 下载/上传路径历史上给数据流 180 秒读写超时，保持不变。
        self.open_data_line_with_timeout(cmd.as_bytes(), Duration::from_secs(180))
    }

    /// 发送原始命令字节并返回数据流；对应 aioftp 的下载命令流程。
    pub(crate) fn open_data_line(&mut self, line: &[u8]) -> FtpResult<DataStream> {
        self.open_data_line_with_timeout(line, self.io_timeout)
    }

    fn open_data_line_with_timeout(
        &mut self,
        line: &[u8],
        data_timeout: Duration,
    ) -> FtpResult<DataStream> {
        if self.data_open {
            return Err(FtpError::DataConnectionAlreadyOpen);
        }
        check_clean_line(line)?;
        let target = self.negotiate_passive()?;
        let tcp = match &self.passive_builder {
            Some(builder) => builder(target)?,
            None => match &self.socks {
                Some(proxy) => tcp_connect_via_socks(
                    &target.to_string(),
                    proxy,
                    self.connect_timeout,
                    self.io_timeout,
                )?,
                None => tcp_connect(&target.to_string(), self.connect_timeout, self.io_timeout)?,
            },
        };
        let _ = tcp.set_read_timeout(Some(data_timeout));
        let _ = tcp.set_write_timeout(Some(data_timeout));
        let resp = self.send_raw_line(line)?;
        if !matches!(resp.code, 125 | 150) {
            return Err(FtpError::UnexpectedResponse(resp));
        }
        let tls = self.tls.clone();
        let data = if let Some(tls) = tls {
            wrap_tls(tcp, &tls.domain, tls.config)?
        } else {
            InnerStream::Plain(tcp)
        };
        self.data_open = true;
        Ok(DataStream { stream: Some(data) })
    }

    fn negotiate_passive(&mut self) -> FtpResult<SocketAddr> {
        let peer_ip = self.reader.get_ref().peer_ip();
        if self.mode == Mode::ExtendedPassive || matches!(peer_ip, Some(IpAddr::V6(_))) {
            let resp = self.send_command("EPSV")?;
            if resp.code == 229 {
                let port = parse_epsv_port(&resp.text())?;
                let ip = peer_ip.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
                return Ok(SocketAddr::new(ip, port));
            }
            if self.mode == Mode::ExtendedPassive && matches!(peer_ip, Some(IpAddr::V6(_))) {
                return Err(FtpError::UnexpectedResponse(resp));
            }
        }
        let resp = self.command("PASV", &[227])?;
        parse_pasv_addr(&resp.text(), peer_ip, self.nat_workaround)
    }

    fn command(&mut self, cmd: &str, expected: &[u16]) -> FtpResult<Response> {
        let resp = self.send_command(cmd)?;
        if expected.contains(&resp.code) {
            Ok(resp)
        } else {
            Err(FtpError::UnexpectedResponse(resp))
        }
    }

    fn send_command(&mut self, cmd: &str) -> FtpResult<Response> {
        self.send_raw_line(cmd.as_bytes())
    }

    /// 按原样发送一行命令（自动追加 CRLF），用于按连接编码发送非 ASCII 参数。
    pub(crate) fn send_raw_line(&mut self, line: &[u8]) -> FtpResult<Response> {
        check_clean_line(line)?;
        let mut data = Vec::with_capacity(line.len() + 2);
        data.extend_from_slice(line);
        data.extend_from_slice(b"\r\n");
        self.reader.get_mut().write_all(&data)?;
        self.reader.get_mut().flush()?;
        self.read_reply()
    }

    fn expect_reply(&mut self, expected: &[u16]) -> FtpResult<Response> {
        let resp = self.read_reply()?;
        if expected.contains(&resp.code) {
            Ok(resp)
        } else {
            Err(FtpError::UnexpectedResponse(resp))
        }
    }

    fn read_reply(&mut self) -> FtpResult<Response> {
        let mut first = Vec::new();
        read_bounded_line(&mut self.reader, &mut first)?;
        let code = parse_code(&first).ok_or(FtpError::BadResponse)?;
        let mut body = first.clone();
        if first.get(3) == Some(&b'-') {
            let prefix = format!("{code:03} ");
            for _ in 0..MAX_REPLY_LINES {
                let mut next = Vec::new();
                read_bounded_line(&mut self.reader, &mut next)?;
                body.extend_from_slice(&next);
                if next.starts_with(prefix.as_bytes()) {
                    return Ok(Response { code, body });
                }
            }
            return Err(FtpError::BadResponse);
        }
        Ok(Response { code, body })
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, out: &mut Vec<u8>) -> FtpResult<()> {
    out.clear();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Err(FtpError::ConnectionError(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "FTP control connection closed",
            )));
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len() + take > MAX_REPLY_LINE_BYTES {
                return Err(FtpError::BadResponse);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(());
        }
        let len = buf.len();
        if out.len() + len > MAX_REPLY_LINE_BYTES {
            return Err(FtpError::BadResponse);
        }
        out.extend_from_slice(buf);
        reader.consume(len);
    }
}

fn parse_code(line: &[u8]) -> Option<u16> {
    if line.len() < 3 || !line[..3].iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(&line[..3]).ok()?.parse::<u16>().ok()
}

fn parse_pasv_addr(
    line: &str,
    peer_ip: Option<IpAddr>,
    nat_workaround: bool,
) -> FtpResult<SocketAddr> {
    let open = line
        .find('(')
        .ok_or(FtpError::InvalidAddress("PASV reply has no '('".into()))?;
    let close = line[open + 1..]
        .find(')')
        .ok_or(FtpError::InvalidAddress("PASV reply has no ')'".into()))?
        + open
        + 1;
    let parts: Vec<&str> = line[open + 1..close].split(',').collect();
    if parts.len() != 6 {
        return Err(FtpError::InvalidAddress(format!(
            "PASV reply does not contain six numbers: {line}"
        )));
    }
    let nums: Vec<u16> = parts
        .iter()
        .map(|p| {
            p.trim()
                .parse::<u16>()
                .map_err(|_| FtpError::InvalidAddress(format!("invalid PASV number: {p}")))
        })
        .collect::<FtpResult<Vec<_>>>()?;
    if nums.iter().any(|n| *n > 255) {
        return Err(FtpError::InvalidAddress("PASV number out of range".into()));
    }
    let port = (nums[4] << 8) | nums[5];
    let advertised = IpAddr::V4(Ipv4Addr::new(
        nums[0] as u8,
        nums[1] as u8,
        nums[2] as u8,
        nums[3] as u8,
    ));
    let ip = if nat_workaround {
        peer_ip.unwrap_or(advertised)
    } else {
        advertised
    };
    Ok(SocketAddr::new(ip, port))
}

fn parse_epsv_port(line: &str) -> FtpResult<u16> {
    let open = line
        .find('(')
        .ok_or(FtpError::InvalidAddress("EPSV reply has no '('".into()))?;
    let rest = &line[open + 1..];
    let close = rest
        .find(')')
        .ok_or(FtpError::InvalidAddress("EPSV reply has no ')'".into()))?;
    let inner = &rest[..close];
    let mut chars = inner.chars();
    let delim = chars
        .next()
        .ok_or(FtpError::InvalidAddress("EPSV reply is empty".into()))?;
    let fields: Vec<&str> = inner.split(delim).collect();
    if fields.len() != 5 {
        return Err(FtpError::InvalidAddress(format!(
            "EPSV reply does not contain four fields: {line}"
        )));
    }
    fields[3]
        .parse::<u16>()
        .map_err(|_| FtpError::InvalidAddress(format!("invalid EPSV port: {}", fields[3])))
}

fn parse_mdtm_timestamp(text: &str) -> FtpResult<i64> {
    let raw = text
        .strip_prefix("213")
        .unwrap_or(text)
        .trim()
        .split_whitespace()
        .next()
        .ok_or(FtpError::BadResponse)?;
    let bytes = raw.as_bytes();
    if bytes.len() < 14 || !bytes[..14].iter().all(u8::is_ascii_digit) {
        return Err(FtpError::BadResponse);
    }
    let num = |a: usize, b: usize| -> FtpResult<i64> {
        std::str::from_utf8(&bytes[a..b])
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or(FtpError::BadResponse)
    };
    let year = num(0, 4)?;
    let month = num(4, 6)?;
    let day = num(6, 8)?;
    let hour = num(8, 10)?;
    let minute = num(10, 12)?;
    let second = num(12, 14)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return Err(FtpError::BadResponse);
    }
    Ok(days_from_civil(year, month as u32, day as u32) * 86_400
        + hour * 3600
        + minute * 60
        + second)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn serve_one(
        replies: Vec<&'static str>,
        script: impl FnOnce(&mut TcpStream) + Send + 'static,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for reply in replies {
                stream.write_all(reply.as_bytes()).unwrap();
            }
            script(&mut stream);
            let _ = reader;
        });
        (addr, handle)
    }

    #[test]
    fn parses_reply_codes_and_pasv_and_epsv() {
        assert_eq!(parse_code(b"220 hi\r\n"), Some(220));
        assert_eq!(parse_code(b"nope"), None);
        let addr =
            parse_pasv_addr("227 Entering Passive Mode (127,0,0,1,4,1)", None, false).unwrap();
        assert_eq!(addr, "127.0.0.1:1025".parse().unwrap());
        let nat = parse_pasv_addr(
            "227 Entering Passive Mode (10,0,0,1,4,1)",
            Some("127.0.0.1".parse().unwrap()),
            true,
        )
        .unwrap();
        assert_eq!(nat, "127.0.0.1:1025".parse().unwrap());
        assert_eq!(
            parse_epsv_port("229 Entering Extended Passive Mode (|||6446|)").unwrap(),
            6446
        );
        assert!(parse_epsv_port("229 bad").is_err());
    }

    #[test]
    fn parses_mdtm_and_rejects_bad_inputs() {
        assert_eq!(parse_mdtm_timestamp("213 19700101000000").unwrap(), 0);
        assert_eq!(
            parse_mdtm_timestamp("213 20240102030405").unwrap(),
            1_704_164_645
        );
        assert!(parse_mdtm_timestamp("213 20241301000000").is_err());
        assert!(parse_mdtm_timestamp("213 garbage").is_err());
        assert!(check_clean_arg("ok").is_ok());
        assert!(matches!(
            check_clean_arg("a\r\nb"),
            Err(FtpError::InvalidAddress(_))
        ));
    }

    #[test]
    fn login_and_pwd_over_local_ftp_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"220 ready\r\n").unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut lines = Vec::new();
            for _ in 0..4 {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let reply = if line.starts_with("USER ") {
                    "331 password\r\n"
                } else if line.starts_with("PASS ") {
                    "230 logged in\r\n"
                } else if line.starts_with("PWD") {
                    "257 \"/pub\" is cwd\r\n"
                } else if line.starts_with("QUIT") {
                    "221 bye\r\n"
                } else {
                    "500 no\r\n"
                };
                lines.push(line.trim().to_string());
                stream.write_all(reply.as_bytes()).unwrap();
            }
            lines
        });
        let mut c = FtpClient::connect(&addr).unwrap();
        c.login("u", "p").unwrap();
        assert_eq!(c.pwd().unwrap(), "/pub");
        c.quit().unwrap();
        let lines = server.join().unwrap();
        assert_eq!(lines[0], "USER u");
        assert_eq!(lines[1], "PASS p");
    }

    #[test]
    fn reply_split_and_multiline_are_parsed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"220 ready\r\n").unwrap();
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf);
            stream.write_all(b"200-welcome\r\n200 done\r\n").unwrap();
        });
        let mut c = FtpClient::connect(&addr).unwrap();
        let resp = c.send_command("NOOP").unwrap();
        assert_eq!(resp.code, 200);
        assert!(resp.text().contains("welcome"));
        let _ = server.join();
    }
}
