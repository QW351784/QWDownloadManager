use super::*;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServerEncoding {
    Utf8,
    Gbk,
}

impl Default for ServerEncoding {
    fn default() -> Self {
        Self::Utf8
    }
}

#[derive(Clone)]
pub(crate) struct FtpServerConfig {
    pub(crate) files: BTreeMap<String, Vec<u8>>,
    pub(crate) banner: String,
    pub(crate) encoding: ServerEncoding,
    pub(crate) supports_utf8: bool,
    pub(crate) supports_mlst: bool,
    pub(crate) supports_list: bool,
    pub(crate) supports_size: bool,
    pub(crate) supports_rest: bool,
    pub(crate) credentials: Option<(String, String)>,
    pub(crate) stall_banner: bool,
}

impl Default for FtpServerConfig {
    fn default() -> Self {
        Self {
            files: BTreeMap::new(),
            banner: "ready".to_string(),
            encoding: ServerEncoding::Utf8,
            supports_utf8: true,
            supports_mlst: true,
            supports_list: true,
            supports_size: true,
            supports_rest: true,
            credentials: None,
            stall_banner: false,
        }
    }
}

pub(crate) struct TestFtpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestFtpServer {
    pub(crate) fn start(config: FtpServerConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let config = Arc::new(config);
        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let config = Arc::clone(&config);
                        thread::spawn(move || {
                            let _ = handle_client(stream, config);
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("ftp://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for TestFtpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn encode_server(text: &str, encoding: ServerEncoding) -> Vec<u8> {
    match encoding {
        ServerEncoding::Utf8 => text.as_bytes().to_vec(),
        ServerEncoding::Gbk => encoding_rs::GBK.encode(text).0.into_owned(),
    }
}

fn decode_server(bytes: &[u8], encoding: ServerEncoding) -> Option<String> {
    match encoding {
        ServerEncoding::Utf8 => std::str::from_utf8(bytes).ok().map(str::to_string),
        ServerEncoding::Gbk => {
            let (text, _, had_errors) = encoding_rs::GBK.decode(bytes);
            if had_errors {
                None
            } else {
                Some(text.into_owned())
            }
        }
    }
}

fn send_line(stream: &mut TcpStream, text: &str, encoding: ServerEncoding) -> io::Result<()> {
    let mut bytes = encode_server(text, encoding);
    bytes.extend_from_slice(b"\r\n");
    stream.write_all(&bytes)?;
    stream.flush()
}

fn send_multiline(stream: &mut TcpStream, text: &str, encoding: ServerEncoding) -> io::Result<()> {
    let mut bytes = encode_server(text, encoding);
    bytes.extend_from_slice(b"\r\n");
    stream.write_all(&bytes)?;
    stream.flush()
}

fn children(files: &BTreeMap<String, Vec<u8>>, folder: &str) -> Vec<(String, &'static str, usize)> {
    let prefix = if folder == "/" {
        "/".to_string()
    } else {
        format!("{}/", folder.trim_end_matches('/'))
    };
    let mut entries: BTreeMap<String, (&'static str, usize)> = BTreeMap::new();
    for (path, data) in files {
        let Some(rest) = path.strip_prefix(&prefix) else {
            continue;
        };
        if let Some((directory, _)) = rest.split_once('/') {
            entries.entry(directory.to_string()).or_insert(("dir", 0));
        } else {
            entries.insert(rest.to_string(), ("file", data.len()));
        }
    }
    entries
        .into_iter()
        .map(|(name, (kind, size))| (name, kind, size))
        .collect()
}

fn is_dir(files: &BTreeMap<String, Vec<u8>>, path: &str) -> bool {
    if path == "/" {
        return true;
    }
    let prefix = format!("{}/", path.trim_end_matches('/'));
    files.keys().any(|name| name.starts_with(&prefix))
}

fn accept_data(listener: TcpListener) -> io::Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "data connection timed out",
    ))
}

fn transfer_data(listener: Option<TcpListener>, payload: &[u8]) -> io::Result<()> {
    let listener = listener
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no passive listener"))?;
    let mut stream = accept_data(listener)?;
    let _ = stream.write_all(payload);
    let _ = stream.flush();
    drop(stream);
    Ok(())
}

fn handle_client(mut stream: TcpStream, config: Arc<FtpServerConfig>) -> io::Result<()> {
    if config.stall_banner {
        let mut byte = [0u8; 1];
        let _ = stream.read(&mut byte);
        return Ok(());
    }
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut encoding = config.encoding;
    let mut user = String::new();
    let mut offset: usize = 0;
    let mut passive: Option<TcpListener> = None;

    send_line(&mut stream, &format!("220 {}", config.banner), encoding)?;
    loop {
        let mut raw = Vec::new();
        let count = reader.read_until(b'\n', &mut raw)?;
        if count == 0 {
            break;
        }
        while matches!(raw.last(), Some(b'\n') | Some(b'\r')) {
            raw.pop();
        }
        let Some(line) = decode_server(&raw, encoding) else {
            send_line(&mut stream, "550 Invalid encoding", encoding)?;
            continue;
        };
        let (command, argument) = match line.split_once(' ') {
            Some((command, argument)) => (command.to_ascii_uppercase(), argument.to_string()),
            None => (line.to_ascii_uppercase(), String::new()),
        };

        match command.as_str() {
            "USER" => {
                user = argument;
                send_line(&mut stream, "331 Password required", encoding)?;
            }
            "PASS" => {
                if let Some((expected_user, expected_password)) = &config.credentials {
                    if user != *expected_user || argument != *expected_password {
                        send_line(&mut stream, "530 Login incorrect", encoding)?;
                        continue;
                    }
                }
                send_line(&mut stream, "230 Logged in", encoding)?;
            }
            "OPTS" => {
                if argument.eq_ignore_ascii_case("UTF8 ON") && config.supports_utf8 {
                    encoding = ServerEncoding::Utf8;
                    send_line(&mut stream, "200 UTF8 set to on", encoding)?;
                } else {
                    send_line(&mut stream, "502 Command not implemented", encoding)?;
                }
            }
            "TYPE" => {
                send_line(&mut stream, "200 Type set", encoding)?;
            }
            "REST" => {
                if config.supports_rest {
                    match argument.parse::<usize>() {
                        Ok(value) => {
                            offset = value;
                            send_line(
                                &mut stream,
                                &format!("350 Restarting at {value}"),
                                encoding,
                            )?;
                        }
                        Err(_) => send_line(&mut stream, "501 Invalid offset", encoding)?,
                    }
                } else {
                    send_line(&mut stream, "502 REST not supported", encoding)?;
                }
            }
            "SIZE" => {
                if !config.supports_size {
                    send_line(&mut stream, "502 SIZE not supported", encoding)?;
                } else if let Some(data) = config.files.get(&argument) {
                    send_line(&mut stream, &format!("213 {}", data.len()), encoding)?;
                } else {
                    send_line(&mut stream, "550 Not a regular file", encoding)?;
                }
            }
            "CWD" => {
                if is_dir(&config.files, &argument) {
                    send_line(&mut stream, "250 Directory changed", encoding)?;
                } else {
                    send_line(&mut stream, "550 Not a directory", encoding)?;
                }
            }
            "MLST" => {
                if !config.supports_mlst {
                    send_line(&mut stream, "502 MLST not supported", encoding)?;
                } else if let Some(data) = config.files.get(&argument) {
                    let response = format!(
                        "250-Listing\r\n type=file;size={}; {}\r\n250 End",
                        data.len(),
                        argument
                    );
                    send_multiline(&mut stream, &response, encoding)?;
                } else if is_dir(&config.files, &argument) {
                    let kind = if argument == "/" { "cdir" } else { "dir" };
                    let response = format!("250-Listing\r\n type={kind}; {}\r\n250 End", argument);
                    send_multiline(&mut stream, &response, encoding)?;
                } else {
                    send_line(&mut stream, "550 No such file", encoding)?;
                }
            }
            "PASV" | "EPSV" => match TcpListener::bind("127.0.0.1:0") {
                Ok(listener) => {
                    let port = listener.local_addr().unwrap().port();
                    passive = Some(listener);
                    if command == "EPSV" {
                        send_line(
                            &mut stream,
                            &format!("229 Entering Extended Passive Mode (|||{port}|)"),
                            encoding,
                        )?;
                    } else {
                        send_line(
                            &mut stream,
                            &format!(
                                "227 Entering Passive Mode (127,0,0,1,{}, {})",
                                port >> 8,
                                port & 255
                            )
                            .replace(", ", ","),
                            encoding,
                        )?;
                    }
                }
                Err(_) => send_line(&mut stream, "425 Cannot open passive", encoding)?,
            },
            "MLSD" => {
                let directory = if argument.is_empty() {
                    "/".to_string()
                } else {
                    argument.clone()
                };
                if !config.supports_mlst {
                    send_line(&mut stream, "502 MLSD not supported", encoding)?;
                } else if !is_dir(&config.files, &directory) {
                    send_line(&mut stream, "550 Not a directory", encoding)?;
                } else {
                    let mut text = String::new();
                    for (name, kind, size) in children(&config.files, &directory) {
                        text.push_str(&format!("type={kind};size={size}; {name}\r\n"));
                    }
                    send_line(&mut stream, "150 Opening data connection", encoding)?;
                    transfer_data(passive.take(), &encode_server(&text, encoding))?;
                    send_line(&mut stream, "226 Transfer complete", encoding)?;
                }
            }
            "LIST" => {
                let directory = if argument.is_empty() {
                    "/".to_string()
                } else {
                    argument.clone()
                };
                if !config.supports_list {
                    send_line(&mut stream, "550 LIST denied", encoding)?;
                } else if !is_dir(&config.files, &directory) {
                    send_line(&mut stream, "550 Not a directory", encoding)?;
                } else {
                    let mut text = String::new();
                    for (name, kind, size) in children(&config.files, &directory) {
                        let permission = if kind == "dir" {
                            "drwxr-xr-x"
                        } else {
                            "-rw-r--r--"
                        };
                        text.push_str(&format!(
                            "{permission} 1 owner group {size} Jan 01 00:00 {name}\r\n"
                        ));
                    }
                    send_line(&mut stream, "150 Opening data connection", encoding)?;
                    transfer_data(passive.take(), &encode_server(&text, encoding))?;
                    send_line(&mut stream, "226 Transfer complete", encoding)?;
                }
            }
            "RETR" => {
                if let Some(data) = config.files.get(&argument) {
                    let payload = if offset < data.len() {
                        data[offset..].to_vec()
                    } else {
                        Vec::new()
                    };
                    offset = 0;
                    send_line(&mut stream, "150 Opening data connection", encoding)?;
                    transfer_data(passive.take(), &payload)?;
                    send_line(&mut stream, "226 Transfer complete", encoding)?;
                } else {
                    offset = 0;
                    send_line(&mut stream, "550 File not found", encoding)?;
                }
            }
            "QUIT" => {
                send_line(&mut stream, "221 Goodbye", encoding)?;
                break;
            }
            _ => {
                send_line(&mut stream, "502 Command not implemented", encoding)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn files_map(entries: &[(&str, &[u8])]) -> BTreeMap<String, Vec<u8>> {
    entries
        .iter()
        .map(|(path, data)| (path.to_string(), data.to_vec()))
        .collect()
}

fn build_content(length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| ((index * 37 + 11) % 251) as u8)
        .collect()
}

fn options(url: &str, folder: &Path) -> TaskOptions {
    TaskOptions {
        url: url.to_string(),
        output_folder: folder.to_path_buf(),
        ..TaskOptions::default()
    }
}

fn parse_url(url: &str, folder: &Path) -> Result<FtpTask, TaskError> {
    FtpParser::new().parse(&options(url, folder))
}

fn quote_bytes(bytes: &[u8]) -> String {
    let mut result = String::new();
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            result.push(*byte as char);
        } else {
            result.push_str(&format!("%{byte:02X}"));
        }
    }
    result
}

fn run_task(task: &mut FtpTask) -> RunOutcome {
    assert_eq!(task.set_status(TaskStatus::Running), TaskStatus::Running);
    task.run(RunHooks::default()).unwrap()
}

#[test]
fn parse_and_download_single_file_across_subworkers() {
    let content = build_content(200_000);
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[("/pub/data.bin", &content)]),
        ..FtpServerConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_url(&server.url("/pub/data.bin"), dir.path()).unwrap();

    assert_eq!(task.task.name, "data.bin");
    assert_eq!(task.source_type, "file");
    assert_eq!(task.files.len(), 1);
    assert_eq!(task.task.file_size, 200_000);
    assert!(task.steps[0].can_use_range_requests);
    assert!(task.steps[0].base.can_pause);
    assert_eq!(task.steps[0].build_subworkers().len(), 8);

    assert_eq!(run_task(&mut task), RunOutcome::Completed);
    assert_eq!(task.task.status, TaskStatus::Completed);
    assert_eq!(fs::read(dir.path().join("data.bin")).unwrap(), content);
    assert!(!dir.path().join("data.bin.ghd").exists());
    assert!(task.task.can_pause());
}

#[test]
fn parse_and_download_folder_recursively() {
    let a = build_content(5_000);
    let b = build_content(7_000);
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[("/pub/a.bin", &a), ("/pub/sub/b.bin", &b)]),
        ..FtpServerConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_url(&server.url("/pub"), dir.path()).unwrap();

    assert_eq!(task.source_type, "dir");
    assert_eq!(task.task.name, "pub");
    assert_eq!(task.files.len(), 2);
    assert_eq!(task.files[0].relative_path, "a.bin");
    assert_eq!(task.files[1].relative_path, "sub/b.bin");
    assert_eq!(task.task.file_size, 12_000);

    assert_eq!(run_task(&mut task), RunOutcome::Completed);
    assert_eq!(fs::read(dir.path().join("pub/a.bin")).unwrap(), a);
    assert_eq!(fs::read(dir.path().join("pub/sub/b.bin")).unwrap(), b);
    assert_eq!(task.task.status, TaskStatus::Completed);
}

#[test]
fn utf8_file_after_opts_utf8_on_gbk_server() {
    let content = build_content(8_000);
    let remote = "/pub/报告_✓.txt";
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[(remote, &content)]),
        encoding: ServerEncoding::Gbk,
        supports_utf8: true,
        ..FtpServerConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let path = quote_bytes(remote.as_bytes());
    let mut task = parse_url(&server.url(&path), dir.path()).unwrap();
    assert_eq!(task.connection_info.encoding, FtpEncoding::Utf8);
    assert_eq!(task.task.name, "报告_✓.txt");

    assert_eq!(run_task(&mut task), RunOutcome::Completed);
    assert_eq!(fs::read(dir.path().join("报告_✓.txt")).unwrap(), content);
}

#[test]
fn gbk_server_falls_back_to_gb18030_encoding() {
    let content = build_content(12_000);
    let remote = "/资料/说明.txt";
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[(remote, &content)]),
        banner: "欢迎访问文件服务器".to_string(),
        encoding: ServerEncoding::Gbk,
        supports_utf8: false,
        supports_mlst: false,
        supports_size: false,
        supports_list: true,
        ..FtpServerConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let encoded_path = encoding_rs::GBK.encode(remote).0;
    let path = quote_bytes(&encoded_path);
    let mut task = parse_url(&server.url(&path), dir.path()).unwrap();

    assert_eq!(task.connection_info.encoding, FtpEncoding::Gb18030);
    assert_eq!(task.files[0].remote_path, remote);
    assert_eq!(task.files[0].relative_path, "说明.txt");
    assert_eq!(task.task.name, "说明.txt");
    assert!(task.steps[0].can_use_range_requests);

    assert_eq!(run_task(&mut task), RunOutcome::Completed);
    assert_eq!(fs::read(dir.path().join("说明.txt")).unwrap(), content);
}

#[test]
fn size_works_when_mlst_and_list_fail() {
    let content = build_content(16_000);
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[("/drop/archive.bin", &content)]),
        supports_mlst: false,
        supports_list: false,
        supports_size: true,
        ..FtpServerConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_url(&server.url("/drop/archive.bin"), dir.path()).unwrap();

    assert_eq!(task.task.name, "archive.bin");
    assert_eq!(task.task.file_size, 16_000);
    assert_eq!(run_task(&mut task), RunOutcome::Completed);
    assert_eq!(fs::read(dir.path().join("archive.bin")).unwrap(), content);
}

#[test]
fn single_stream_fallback_without_rest_support() {
    let content = build_content(50_000);
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[("/pub/stream.bin", &content)]),
        supports_rest: false,
        ..FtpServerConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_url(&server.url("/pub/stream.bin"), dir.path()).unwrap();

    assert!(!task.steps[0].can_use_range_requests);
    assert!(!task.steps[0].base.can_pause);
    assert!(!task.steps[0].can_pause());
    assert_eq!(task.set_status(TaskStatus::Running), TaskStatus::Running);
    assert!(!task.task.can_pause());
    assert_eq!(
        task.run(RunHooks::default()).unwrap(),
        RunOutcome::Completed
    );
    assert_eq!(task.task.status, TaskStatus::Completed);
    assert_eq!(fs::read(dir.path().join("stream.bin")).unwrap(), content);
    assert!(!dir.path().join("stream.bin.ghd").exists());
}

#[test]
fn invalid_credentials_report_login_failure() {
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[("/a.bin", b"x")]),
        credentials: Some(("alice".to_string(), "secret".to_string())),
        ..FtpServerConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let url = format!("ftp://alice:wrong@127.0.0.1:{}/a.bin", server.port);
    let error = parse_url(&url, dir.path()).unwrap_err();
    assert!(error.to_string().contains("登录认证失败"));
}

#[test]
fn refused_connection_reports_ftp_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let dir = tempfile::tempdir().unwrap();
    let error = parse_url(&format!("ftp://127.0.0.1:{port}/a.bin"), dir.path()).unwrap_err();
    assert!(error.to_string().contains("FTP 错误"));
}

#[test]
fn parse_stalled_server_times_out() {
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[("/a.bin", b"x")]),
        stall_banner: true,
        ..FtpServerConfig::default()
    });
    let parser = FtpParser::with_timeouts(FtpTimeouts {
        connection_timeout: Duration::from_millis(200),
        socket_timeout: Duration::from_millis(200),
        path_timeout: Duration::from_millis(200),
    });
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let error = parser
        .parse(&options(
            &format!("ftp://127.0.0.1:{}/a.bin", server.port),
            dir.path(),
        ))
        .unwrap_err();
    assert!(error.to_string().contains("超时"));
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn error_mapping_matches_upstream() {
    assert_eq!(
        to_task_error(&FtpOpError::Status(530)).to_string(),
        "FTP 登录认证失败"
    );
    assert_eq!(
        to_task_error(&FtpOpError::Status(550)).to_string(),
        "FTP 路径不存在或无权访问"
    );
    assert_eq!(
        to_task_error(&FtpOpError::Status(502)).to_string(),
        "FTP 服务器返回了错误（502）"
    );
    assert_eq!(
        to_task_error(&FtpOpError::Timeout).to_string(),
        "FTP 连接超时"
    );
    assert_eq!(
        to_task_error(&FtpOpError::Other("boom".to_string())).to_string(),
        "FTP 错误：boom"
    );
}

#[test]
fn record_roundtrip_and_subworker_layout() {
    let mut step = FtpStep::new(1, 0, "/pub/data.bin", 200_000, true, 8);
    let subworkers = step.build_subworkers();
    assert_eq!(subworkers.len(), 8);
    assert_eq!(subworkers[0].start, 0);
    assert_eq!(subworkers[0].end, 24_999);
    assert_eq!(subworkers[7].start, 175_000);
    assert_eq!(subworkers[7].end, 199_999);
    for pair in subworkers.windows(2) {
        assert_eq!(pair[0].end + 1, pair[1].start);
    }

    let non_range = FtpStep::new(1, 0, "/stream.bin", 50_000, false, 8);
    let single = non_range.build_subworkers();
    assert_eq!(single.len(), 1);
    assert_eq!((single[0].start, single[0].end), (0, NOT_SUPPORTED));

    let unknown = FtpStep::new(1, 0, "/unknown.bin", 0, true, 8);
    let probe = unknown.build_subworkers();
    assert_eq!(probe.len(), 1);
    assert_eq!((probe[0].start, probe[0].end), (0, UNKNOWN));

    let tiny = FtpStep::new(1, 0, "/tiny.bin", 1, true, 8);
    let tiny_subs = tiny.build_subworkers();
    assert_eq!(tiny_subs.len(), 1);
    assert_eq!((tiny_subs[0].start, tiny_subs[0].end), (0, 0));

    let mut recorded = subworkers;
    recorded[0].received_bytes = 1_234;
    recorded[3].received_bytes = 5;
    let bytes = encode_record_bytes(&recorded);
    assert_eq!(bytes.len(), recorded.len() * 24);
    let parsed = parse_record_bytes(&bytes).unwrap();
    assert_eq!(parsed[0].received_bytes, 1_234);
    assert_eq!(parsed[0].position(), 1_234);
    assert_eq!(parsed[3].received_bytes, 5);

    let dir = tempfile::tempdir().unwrap();
    step.task_output_path = dir.path().join("data.bin");
    step.subworkers = recorded;
    step.save_record().unwrap();
    let loaded = step.load_record();
    assert_eq!(loaded, step.subworkers);
    assert!(parse_record_bytes(&[0u8; 23]).is_none());
}

#[test]
fn task_status_and_selection_match_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let files = vec![
        FtpFile::new(0, "/pub/a.bin", "a.bin", 100),
        FtpFile::new(1, "/pub/b.bin", "b.bin", 200),
    ];
    let info = FtpConnectionInfo::new(
        "ftp",
        "127.0.0.1",
        FTP_DEFAULT_PORT,
        "anonymous",
        "anon@",
        "/pub",
        false,
    );
    let mut task = FtpTask::new(
        "pub",
        "ftp://127.0.0.1/pub",
        dir.path().to_path_buf(),
        info,
        "dir",
        files,
        true,
        8,
    );
    assert_eq!(task.count_selected(), 2);
    assert_eq!(task.task.file_size, 300);
    assert_eq!(
        std::path::Path::new(&task.steps[0].base.output_path),
        dir.path().join("pub").join("a.bin")
    );
    assert!(task.is_output_folder());

    task.set_selection(&[1]);
    assert_eq!(task.count_selected(), 1);
    assert_eq!(task.task.file_size, 200);
    assert_eq!(task.set_status(TaskStatus::Running), TaskStatus::Running);
    assert_eq!(
        task.set_status(TaskStatus::Completed),
        TaskStatus::Completed
    );
    assert_eq!(task.steps[1].base.status, TaskStatus::Completed);
    assert_eq!(task.steps[1].base.progress, 100.0);
    assert_eq!(task.steps[0].base.status, TaskStatus::Waiting);

    task.reset();
    assert_eq!(task.task.status, TaskStatus::Waiting);
    assert_eq!(task.task.completed_at, 0);
    assert!(task.files.iter().all(|file| file.downloaded_bytes == 0));
    assert!(task.files.iter().all(|file| !file.completed));

    let mut step = FtpStep::new(1, 0, "/pub/a.bin", 100, true, 8);
    step.set_status(TaskStatus::Completed);
    assert_eq!(step.base.received_bytes, 100);
    assert_eq!(step.base.progress, 100.0);
}

#[test]
fn pause_preserves_gbd_record_and_resume_completes() {
    let content = build_content(1_000_000);
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[("/pub/big.bin", &content)]),
        ..FtpServerConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let mut parse_options = options(&server.url("/pub/big.bin"), dir.path());
    parse_options.subworker_count = 2;
    let mut task = FtpParser::new().parse(&parse_options).unwrap();
    assert!(task.task.file_size == 1_000_000);
    task.set_status(TaskStatus::Running);

    let cancel = Arc::new(AtomicBool::new(false));
    let reported = Arc::new(AtomicUsize::new(0));
    let cancel_for_report = Arc::clone(&cancel);
    let reported_for_report = Arc::clone(&reported);
    let cancel_for_check = Arc::clone(&cancel);
    let hooks = RunHooks {
        report_speed: Arc::new(move |bytes| {
            let total =
                reported_for_report.fetch_add(bytes as usize, Ordering::SeqCst) + bytes as usize;
            if total >= 256 * 1024 {
                cancel_for_report.store(true, Ordering::SeqCst);
            }
        }),
        cancelled: Arc::new(move || cancel_for_check.load(Ordering::SeqCst)),
        ..RunHooks::default()
    };
    let outcome = task.run(hooks).unwrap();
    assert_eq!(outcome, RunOutcome::Cancelled);
    assert_eq!(task.task.status, TaskStatus::Paused);

    let record_path = dir.path().join("big.bin.ghd");
    assert!(record_path.exists());
    let raw = fs::read(&record_path).unwrap();
    let record = parse_record_bytes(&raw).unwrap();
    assert_eq!(record.len(), 2);
    let received: i64 = record.iter().map(|item| item.received_bytes).sum();
    assert!(received > 0 && received < 1_000_000, "received={received}");

    assert_eq!(run_task(&mut task), RunOutcome::Completed);
    assert_eq!(fs::read(dir.path().join("big.bin")).unwrap(), content);
    assert!(!record_path.exists());
    assert_eq!(task.task.status, TaskStatus::Completed);
}

struct TestSocksProxy {
    port: u16,
    connections: Arc<AtomicUsize>,
}

impl TestSocksProxy {
    fn start(credentials: Option<(&'static str, &'static str)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&connections);
        thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut client) = incoming else { break };
                counter.fetch_add(1, Ordering::SeqCst);
                thread::spawn(move || {
                    let mut head = [0u8; 2];
                    client.read_exact(&mut head).unwrap();
                    let mut methods = vec![0u8; head[1] as usize];
                    client.read_exact(&mut methods).unwrap();
                    if let Some((user, pass)) = credentials {
                        client.write_all(&[5, 2]).unwrap();
                        let mut auth_head = [0u8; 2];
                        client.read_exact(&mut auth_head).unwrap();
                        let mut username = vec![0u8; auth_head[1] as usize];
                        client.read_exact(&mut username).unwrap();
                        let mut plen = [0u8; 1];
                        client.read_exact(&mut plen).unwrap();
                        let mut password = vec![0u8; plen[0] as usize];
                        client.read_exact(&mut password).unwrap();
                        if username != user.as_bytes() || password != pass.as_bytes() {
                            client.write_all(&[1, 1]).unwrap();
                            return;
                        }
                        client.write_all(&[1, 0]).unwrap();
                    } else {
                        client.write_all(&[5, 0]).unwrap();
                    }
                    let mut request = [0u8; 4];
                    client.read_exact(&mut request).unwrap();
                    let host = match request[3] {
                        1 => {
                            let mut octets = [0u8; 4];
                            client.read_exact(&mut octets).unwrap();
                            std::net::Ipv4Addr::from(octets).to_string()
                        }
                        3 => {
                            let mut len = [0u8; 1];
                            client.read_exact(&mut len).unwrap();
                            let mut name = vec![0u8; len[0] as usize];
                            client.read_exact(&mut name).unwrap();
                            String::from_utf8(name).unwrap()
                        }
                        4 => {
                            let mut octets = [0u8; 16];
                            client.read_exact(&mut octets).unwrap();
                            format!("[{}]", std::net::Ipv6Addr::from(octets))
                        }
                        _ => return,
                    };
                    let mut port = [0u8; 2];
                    client.read_exact(&mut port).unwrap();
                    let port = u16::from_be_bytes(port);
                    let Ok(mut upstream) = TcpStream::connect(format!("{host}:{port}")) else {
                        client.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
                        return;
                    };
                    client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).unwrap();
                    let mut client_reader = client.try_clone().unwrap();
                    let mut upstream_writer = upstream.try_clone().unwrap();
                    thread::spawn(move || {
                        let _ = io::copy(&mut client_reader, &mut upstream_writer);
                    });
                    let _ = io::copy(&mut upstream, &mut client);
                    let _ = client.shutdown(std::net::Shutdown::Write);
                });
            }
        });
        Self { port, connections }
    }
}

#[test]
fn ftp_proxy_selection_only_accepts_socks_schemes() {
    assert!(select_ftp_proxy("Off", Some("socks5://127.0.0.1:1080")).is_none());
    assert!(select_ftp_proxy("http://127.0.0.1:8080", None).is_none());
    assert!(select_ftp_proxy("Auto", Some("http://127.0.0.1:8080")).is_none());
    let custom = select_ftp_proxy("socks5://user:pass@127.0.0.1:1080", None).unwrap();
    assert_eq!(custom.version, 5);
    assert_eq!(custom.username.as_deref(), Some("user"));
    assert_eq!(custom.password.as_deref(), Some("pass"));
    let auto = select_ftp_proxy("Auto", Some("socks4a://127.0.0.1:1081")).unwrap();
    assert_eq!(auto.version, 4);
}

#[test]
fn ftp_client_uses_socks5_proxy_with_auth_for_control_and_data() {
    let content = build_content(16_000);
    let server = TestFtpServer::start(FtpServerConfig {
        files: files_map(&[("/pub/data.bin", &content)]),
        ..FtpServerConfig::default()
    });
    let socks = TestSocksProxy::start(Some(("user name", "p@ss")));
    let proxy = SocksProxy::parse(&format!(
        "socks5h://user%20name:p%40ss@127.0.0.1:{}",
        socks.port
    ))
    .unwrap();
    assert_eq!(proxy.username.as_deref(), Some("user name"));
    assert_eq!(proxy.password.as_deref(), Some("p@ss"));

    let target = format!("127.0.0.1:{}", server.port);
    let timeout = Duration::from_secs(5);
    let tcp = tcp_connect_via_socks(&target, &proxy, timeout, timeout).unwrap();
    let mut client = FtpClient::connect_with_stream_and_timeouts(tcp, timeout, timeout).unwrap();
    client.set_socks_proxy(Some(proxy));
    let user = client.send_raw_line(b"USER anonymous").unwrap();
    assert!(matches!(user.code, 230 | 331));
    if user.code == 331 {
        let pass = client.send_raw_line(b"PASS anonymous@").unwrap();
        assert_eq!(pass.code, 230);
    }
    let mut stream = client.open_data_line(b"RETR /pub/data.bin").unwrap();
    let mut downloaded = Vec::new();
    stream.read_to_end(&mut downloaded).unwrap();
    assert_eq!(downloaded, content);
    assert_eq!(socks.connections.load(Ordering::SeqCst), 2);
}

#[test]
fn ftp_socks4a_connector_reaches_target_with_domain_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4];
            if stream.read_exact(&mut buf).is_ok() {
                let _ = stream.write_all(&buf);
            }
        }
    });
    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let Ok((mut client, _)) = proxy_listener.accept() else {
            return;
        };
        let mut header = [0u8; 8];
        client.read_exact(&mut header).unwrap();
        assert_eq!(header[0], 4);
        assert_eq!(header[1], 1);
        assert_eq!(&header[4..8], &[0, 0, 0, 1]);
        let mut userid = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            client.read_exact(&mut byte).unwrap();
            if byte[0] == 0 {
                break;
            }
            userid.push(byte[0]);
        }
        assert!(userid.is_empty());
        let mut domain = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            client.read_exact(&mut byte).unwrap();
            if byte[0] == 0 {
                break;
            }
            domain.push(byte[0]);
        }
        assert_eq!(String::from_utf8(domain).unwrap(), "localhost");
        let upstream = TcpStream::connect(format!("127.0.0.1:{echo_port}")).unwrap();
        client.write_all(&[0, 90, 0, 0, 127, 0, 0, 1]).unwrap();
        let mut client_reader = client.try_clone().unwrap();
        let mut upstream_writer = upstream.try_clone().unwrap();
        thread::spawn(move || {
            let _ = io::copy(&mut client_reader, &mut upstream_writer);
        });
        let mut upstream = upstream;
        let _ = io::copy(&mut upstream, &mut client);
        let _ = client.shutdown(std::net::Shutdown::Write);
    });
    let proxy = SocksProxy::parse(&format!("socks4a://127.0.0.1:{proxy_port}")).unwrap();
    let timeout = Duration::from_secs(5);
    let mut stream =
        tcp_connect_via_socks(&format!("localhost:{echo_port}"), &proxy, timeout, timeout).unwrap();
    stream.write_all(b"ping").unwrap();
    let mut echoed = [0u8; 4];
    stream.read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"ping");
}
