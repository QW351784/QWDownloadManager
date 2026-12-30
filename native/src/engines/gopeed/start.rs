//! Gopeed HTTP 启动与顺序流下载，对应上游 `Start`/`readResolveResp`/`runConnectionFallback`。
//!
//! 本批先落“整文件顺序流”：优先复用 Resolve 保留的响应体（一次性 URL 关键路径），
//! 读失败后按重试策略重新从字节 0 请求。Range 分段与慢启动扩连在下一批接入。
//! 读缓冲、进度计数、文件截断与错误分类与上游一致。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::engines::gopeed::response::HttpResponse;

use crate::engines::gopeed::checksum::verify_checksum;
use crate::engines::gopeed::fetcher::{CONN_READ_BUFFER_SIZE, READ_TIMEOUT};
use crate::engines::gopeed::http::{ChecksumOption, Config, Stats, StatsConnection};
use crate::engines::gopeed::resolve::{build_client, send_once, ResolveMeta, ResolveOutcome};
use crate::engines::timeout_reader::TimeoutReader;

pub const ERR_INCOMPLETE_RESPONSE: &str = "incomplete HTTP response";

#[derive(Clone, Debug)]
pub struct StartError {
    pub message: String,
    pub cancelled: bool,
    /// 整份文件下完但校验和不符；上游据此要求下次 Start 全量重下。
    pub checksum_failed: bool,
}

impl StartError {
    pub(crate) fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: false,
            checksum_failed: false,
        }
    }

    pub(crate) fn cancelled() -> Self {
        Self {
            message: "download cancelled".to_string(),
            cancelled: true,
            checksum_failed: false,
        }
    }

    /// 校验和不符：不按普通错误自动重试，交由调用方决定是否全量重下。
    pub(crate) fn checksum(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: false,
            checksum_failed: true,
        }
    }
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StartError {}

/// 写入节流钩子：每写出一块调用一次，由调用方决定休眠多久。
pub type Pacer = Arc<dyn Fn(u64) + Send + Sync>;

#[derive(Default)]
pub struct Progress {
    pub(crate) downloaded: AtomicI64,
    pub(crate) total: AtomicI64,
    pacer: std::sync::Mutex<Option<Pacer>>,
    /// 上游 `Stats()` 的连接快照；连接创建/写入/重试/结束时更新。
    stats: Mutex<StatsState>,
    /// Resolve 预取已写入的字节数（`resolveDataPos`）。
    prefetched: AtomicI64,
    /// 整个下载已成功结束（上游 `stateDone`）。
    terminal: AtomicBool,
}

#[derive(Default)]
struct StatsState {
    connections: Vec<StatsConnection>,
}

impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Progress")
            .field("downloaded", &self.downloaded())
            .field("total", &self.total())
            .finish_non_exhaustive()
    }
}

impl Progress {
    pub fn downloaded(&self) -> i64 {
        self.downloaded.load(Ordering::SeqCst)
    }

    pub fn total(&self) -> i64 {
        self.total.load(Ordering::SeqCst)
    }

    /// 多连接写入时累加已下载字节。
    pub fn add(&self, bytes: i64) {
        self.downloaded.fetch_add(bytes, Ordering::SeqCst);
    }

    /// 接入全局限速；`None` 表示不限速。对应上游 Fetcher 的下载速率限制。
    pub fn set_pacer(&self, pacer: Option<Pacer>) {
        *self.pacer.lock().unwrap() = pacer;
    }

    /// 每写出一块后按限速休眠；锁只在取钩子时持有，避免阻塞其他连接。
    pub fn pace(&self, bytes: u64) {
        let pacer = self.pacer.lock().unwrap().clone();
        if let Some(pacer) = pacer {
            pacer(bytes);
        }
    }

    /// 新建一条连接并登记快照，返回连接 ID（与创建顺序一致）。
    pub(crate) fn register_connection(&self, downloaded: i64) -> usize {
        let mut stats = self.stats.lock().unwrap();
        let id = stats.connections.len();
        stats.connections.push(StatsConnection {
            downloaded,
            ..Default::default()
        });
        id
    }

    /// 连接读到一块数据；`downloaded` 按块累加。
    pub(crate) fn record_downloaded(&self, id: usize, bytes: i64) {
        let mut stats = self.stats.lock().unwrap();
        if let Some(connection) = stats.connections.get_mut(id) {
            connection.downloaded += bytes;
        }
    }

    /// 顺序流从头重写时覆盖该连接已下载量。
    pub(crate) fn set_downloaded(&self, id: usize, downloaded: i64) {
        let mut stats = self.stats.lock().unwrap();
        if let Some(connection) = stats.connections.get_mut(id) {
            connection.downloaded = downloaded;
        }
    }

    pub(crate) fn record_retry(&self, id: usize) {
        let mut stats = self.stats.lock().unwrap();
        if let Some(connection) = stats.connections.get_mut(id) {
            connection.retry_times += 1;
        }
    }

    pub(crate) fn mark_completed(&self, id: usize) {
        let mut stats = self.stats.lock().unwrap();
        if let Some(connection) = stats.connections.get_mut(id) {
            connection.completed = true;
        }
    }

    pub(crate) fn mark_failed(&self, id: usize) {
        let mut stats = self.stats.lock().unwrap();
        if let Some(connection) = stats.connections.get_mut(id) {
            connection.failed = true;
        }
    }

    pub(crate) fn set_prefetched(&self, bytes: i64) {
        self.prefetched.store(bytes, Ordering::SeqCst);
    }

    /// 整个下载成功结束；对应上游终态 `stateDone`。
    pub(crate) fn finish(&self) {
        self.terminal.store(true, Ordering::SeqCst);
    }

    /// 上游 `Stats()` + `averageConnectionTotal`：按当前连接数重算每连接均分总量，
    /// 终态下未失败的连接都视为完成；没有正式连接但预取有数据时合成一条聚合连接。
    pub fn stats(&self) -> Stats {
        let total = self.total();
        let terminal = self.terminal.load(Ordering::SeqCst);
        let prefetched = self.prefetched.load(Ordering::SeqCst);
        let mut connections = self.stats.lock().unwrap().connections.clone();
        let mut count = connections.len();
        if count == 0 && prefetched > 0 {
            let mut downloaded = prefetched;
            if terminal && total > downloaded {
                downloaded = total;
            }
            connections.push(StatsConnection {
                downloaded,
                completed: terminal,
                ..Default::default()
            });
            count = 1;
        }
        let average = if total > 0 && count > 0 {
            (total + count as i64 - 1) / count as i64
        } else {
            0
        };
        for connection in &mut connections {
            connection.total = average;
            if terminal && !connection.failed {
                connection.completed = true;
            }
        }
        Stats { connections }
    }
}

#[derive(Clone, Debug)]
pub struct StartOutcome {
    pub downloaded: i64,
    pub size: i64,
    pub attempts: u32,
    /// 本次实际用到的连接数（顺序流恒为 1）。
    pub connections: usize,
}

/// 上游 `Start` 的附加选项；对应 `meta.Opts.Extra.(*fhttp.OptsExtra)` 里与本层相关的字段。
#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    /// 完成校验；`None` 表示未配置。
    pub checksum: Option<ChecksumOption>,
}

/// 上游 `Start` 的当前实现：顺序流下载整个资源。
pub fn start(
    outcome: ResolveOutcome,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
) -> Result<StartOutcome, StartError> {
    start_with_options(
        outcome,
        config,
        target,
        progress,
        cancelled,
        &StartOptions::default(),
    )
}

pub fn start_with_options(
    outcome: ResolveOutcome,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    options: &StartOptions,
) -> Result<StartOutcome, StartError> {
    let ResolveOutcome {
        meta,
        response,
        prefetch,
    } = outcome;
    // 上游在 downloadLoop 的 defer 里回写文件时间：无论成功失败都执行。
    let result = start_inner(
        meta.clone(),
        response,
        prefetch,
        config,
        target,
        progress,
        cancelled,
        options,
    );
    apply_server_ctime(config, &meta, target);
    result
}

/// 上游 `setft.SetFileTime(path, now, ctime, ctime)`：把服务器 Last-Modified
/// 写回目标文件的修改时间（创建时间仅 Windows 支持，这里写访问/修改时间）。
pub(crate) fn apply_server_ctime(config: &Config, meta: &ResolveMeta, path: &Path) {
    if !config.use_server_ctime {
        return;
    }
    let Some(file) = meta.resource.files.first() else {
        return;
    };
    let Some(ctime) = file.ctime.as_deref() else {
        return;
    };
    let Ok(time) = httpdate::parse_http_date(ctime) else {
        return;
    };
    let modified = filetime::FileTime::from_system_time(time);
    let _ = filetime::set_file_times(path, filetime::FileTime::now(), modified);
}

fn start_inner(
    meta: ResolveMeta,
    response: Option<HttpResponse>,
    prefetch: Option<crate::engines::gopeed::prefetch::Prefetch>,
    config: &Config,
    target: &Path,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    options: &StartOptions,
) -> Result<StartOutcome, StartError> {
    let size = meta.resource.size.max(0);
    progress.total.store(size, Ordering::SeqCst);
    progress.downloaded.store(0, Ordering::SeqCst);

    if meta.resource.range || meta.range_pending {
        // 跨进程续传：目标文件旁有校验器一致的 `.gopeed` 快照时按剩余区间恢复。
        // 必须在 `prefetch.finish` 之前判断——它会 truncate 目标文件，覆盖已下字节。
        // 对应上游 Restore 后带着 saved connections 重新 Start。
        let resume = if size > 0 {
            crate::engines::gopeed::resume::load_resumable(target, size, &meta.if_range)
        } else {
            None
        };
        if let Some(snapshot) = resume {
            drop(prefetch);
            drop(response);
            progress.set_prefetched(snapshot.downloaded());
            return crate::engines::gopeed::range::start_ranges_resume(
                &meta.req, &meta, config, target, progress, cancelled, options, snapshot,
            );
        }
        // 没有可恢复快照：清掉可能残留的旧快照，再按预取前缀正常开始。
        crate::engines::gopeed::resume::remove_snapshot(target);
        // Range 路径：先把 Resolve 预取到的前缀拷进目标文件，再从该偏移分段。
        // 对应上游 `stopPrefetchAndCopyData` + `resolveDataPos`。
        let mut start_offset = 0i64;
        if let Some(prefetch) = prefetch {
            match prefetch.finish(target) {
                Ok(prefetched) => start_offset = prefetched,
                Err(_) => start_offset = 0,
            }
        }
        drop(response);
        progress.set_prefetched(start_offset);
        return crate::engines::gopeed::range::start_ranges_at(
            &meta.req,
            &meta,
            config,
            target,
            progress,
            cancelled,
            options,
            start_offset,
        );
    }

    // 非 Range 服务无法按区间续传：丢弃可能残留的快照。
    crate::engines::gopeed::resume::remove_snapshot(target);
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| StartError::retryable(format!("create target dir: {error}")))?;
        }
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(target)
        .map_err(|error| StartError::retryable(format!("open target file: {error}")))?;

    let max_attempts = if config.max_retries < 0 {
        u32::MAX
    } else {
        config.max_retries as u32 + 1
    };
    let stats_connection = progress.register_connection(0);
    let mut retained = if meta.reuse_resolve_body {
        response
    } else {
        None
    };
    let mut attempt = 0u32;

    loop {
        attempt += 1;
        if cancelled.load(Ordering::SeqCst) {
            return Err(StartError::cancelled());
        }

        truncate_file(&mut file)?;
        progress.downloaded.store(0, Ordering::SeqCst);
        progress.set_downloaded(stats_connection, 0);

        let body = match retained.take() {
            Some(response) => response,
            None => match request_full(&meta, config) {
                Ok(response) => response,
                Err(error) => {
                    if attempt >= max_attempts {
                        return Err(StartError::retryable(error));
                    }
                    if !wait_retry(attempt, &cancelled) {
                        return Err(StartError::cancelled());
                    }
                    continue;
                }
            },
        };

        let expected_body_size = match validate_sequential_response(&body, size) {
            Ok(expected) => expected,
            Err(error) => return Err(StartError::retryable(error)),
        };
        match read_full_body(
            body,
            &mut file,
            &progress,
            stats_connection,
            &cancelled,
            expected_body_size,
        ) {
            Ok(downloaded) => {
                let final_size = if size > 0 {
                    size
                } else if expected_body_size > 0 {
                    expected_body_size
                } else {
                    downloaded
                };
                progress.total.store(final_size, Ordering::SeqCst);
                progress.downloaded.store(downloaded, Ordering::SeqCst);
                if let Err(error) = file.flush() {
                    return Err(StartError::retryable(format!("flush target file: {error}")));
                }
                // 上游在 downloadLoop 收尾时校验整份文件，失败即 stateError。
                verify_checksum(target, options.checksum.as_ref()).map_err(StartError::checksum)?;
                progress.finish();
                return Ok(StartOutcome {
                    downloaded,
                    size: final_size,
                    attempts: attempt,
                    connections: 1,
                });
            }
            Err(error) => {
                if error.cancelled || error.checksum_failed {
                    return Err(error);
                }
                if attempt >= max_attempts {
                    return Err(error);
                }
                if !wait_retry(attempt, &cancelled) {
                    return Err(StartError::cancelled());
                }
            }
        }
    }
}

fn truncate_file(file: &mut File) -> Result<(), StartError> {
    file.set_len(0)
        .map_err(|error| StartError::retryable(format!("truncate target file: {error}")))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|error| StartError::retryable(format!("seek target file: {error}")))?;
    Ok(())
}

fn request_full(meta: &ResolveMeta, config: &Config) -> Result<HttpResponse, String> {
    // 上游重试沿用 `meta.Req` 的方法/头/体，不能退化成裸 GET。
    let mut req = meta.req.clone();
    req.url = if meta.redirect_url.is_empty() {
        meta.req.url.clone()
    } else {
        meta.redirect_url.clone()
    };
    req.raw_url = req.url.clone();
    let client = build_client(&req).map_err(|error| error.message)?;
    let (_request, response) = send_once(&client, &req, &config.user_agent).map_err(|error| error.message)?;
    let status = response.status().as_u16();
    if status != 200 && status != 206 {
        return Err(format!("http request fail, code:{status}"));
    }
    Ok(response)
}

fn validate_sequential_response(response: &HttpResponse, known_size: i64) -> Result<i64, String> {
    let status = response.status().as_u16();
    if status == 206 {
        // 上游 #1889：顺序重试从字节 0 重写整份文件，未经请求的 206 只有
        // Content-Range 覆盖整个资源时才可接受，避免把后缀写进零填充尾部。
        let content_range = response
            .headers()
            .get("content-range")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let content_length = response.content_length().map(|value| value as i64);
        let (_, total) = crate::engines::gopeed::helper::validate_range_response(
            &content_range,
            content_length,
            0,
            None,
            known_size,
        )?;
        return Ok(total);
    }
    if status == 200 {
        if known_size > 0 {
            if let Some(length) = response.content_length() {
                let length = length as i64;
                if length != known_size {
                    return Err(format!(
                        "{}: Content-Length {length} does not match resource size {known_size}",
                        crate::engines::gopeed::helper::ERR_INVALID_RANGE_RESPONSE
                    ));
                }
            }
            return Ok(known_size);
        }
        return Ok(0);
    }
    Err(format!("http request fail, code:{status}"))
}

fn read_full_body(
    response: HttpResponse,
    file: &mut File,
    progress: &Progress,
    stats_connection: usize,
    cancelled: &AtomicBool,
    expected_size: i64,
) -> Result<i64, StartError> {
    let mut buffer = vec![0u8; CONN_READ_BUFFER_SIZE];
    let mut reader = TimeoutReader::new(response, READ_TIMEOUT);
    let mut downloaded = 0i64;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(StartError::cancelled());
        }
        let read = reader
            .read(&mut buffer)
            .map_err(|error| StartError::retryable(error.to_string()))?;
        if read == 0 {
            ensure_complete(downloaded, expected_size)?;
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|error| StartError::retryable(format!("write target file: {error}")))?;
        downloaded += read as i64;
        progress.downloaded.store(downloaded, Ordering::SeqCst);
        progress.set_downloaded(stats_connection, downloaded);
        progress.pace(read as u64);
    }
    Ok(downloaded)
}

fn ensure_complete(downloaded: i64, expected_size: i64) -> Result<(), StartError> {
    if expected_size > 0 && downloaded != expected_size {
        if downloaded < expected_size {
            return Err(StartError::retryable(format!(
                "{ERR_INCOMPLETE_RESPONSE}: downloaded {downloaded} of {expected_size}"
            )));
        }
        return Err(StartError::retryable(format!(
            "{}: response body length {downloaded}, expected {expected_size}",
            crate::engines::gopeed::helper::ERR_INVALID_RANGE_RESPONSE
        )));
    }
    Ok(())
}

fn wait_retry(attempt: u32, cancelled: &AtomicBool) -> bool {
    let delay = Duration::from_secs(attempt.min(30) as u64);
    let step = Duration::from_millis(50);
    let mut slept = Duration::ZERO;
    while slept < delay {
        if cancelled.load(Ordering::SeqCst) {
            return false;
        }
        let now = delay.saturating_sub(slept).min(step);
        std::thread::sleep(now);
        slept += now;
    }
    !cancelled.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::gopeed::base::Request;
    use std::sync::atomic::AtomicBool;
    use tiny_http::{Header, Response, Server};

    fn serve(body: Vec<u8>) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            while let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(10)) {
                let response = Response::from_data(body.clone()).with_header(
                    Header::from_bytes("Content-Type", "application/octet-stream").unwrap(),
                );
                let _ = request.respond(response);
            }
        });
        address
    }

    fn resolve_once(url: String) -> ResolveOutcome {
        let req = Request {
            raw_url: url.clone(),
            url,
            ..Request::default()
        };
        crate::engines::gopeed::resolve::resolve(&req, &Config::default(), &AtomicBool::new(false))
            .unwrap()
    }

    fn serve_with_last_modified(body: Vec<u8>, last_modified: &'static str) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            while let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(10)) {
                let response = Response::from_data(body.clone())
                    .with_header(
                        Header::from_bytes("Content-Type", "application/octet-stream").unwrap(),
                    )
                    .with_header(Header::from_bytes("Last-Modified", last_modified).unwrap());
                let _ = request.respond(response);
            }
        });
        address
    }

    #[test]
    fn use_server_ctime_rewrites_file_mtime() {
        // 上游 `downloadLoop` 收尾按 `UseServerCtime` 回写文件时间。
        let last_modified = "Wed, 21 Oct 2015 07:28:00 GMT";
        let url = serve_with_last_modified(b"ctime body".to_vec(), last_modified);
        let outcome = resolve_once(url);
        let dir = std::env::temp_dir().join(format!("qwget-gopeed-ctime-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("ctime.bin");
        let config = Config {
            use_server_ctime: true,
            ..Config::default()
        };
        let progress = Arc::new(Progress::default());
        start(
            outcome,
            &config,
            &target,
            progress,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let metadata = std::fs::metadata(&target).unwrap();
        let modified = filetime::FileTime::from_last_modification_time(&metadata);
        let expected =
            filetime::FileTime::from_system_time(httpdate::parse_http_date(last_modified).unwrap());
        assert_eq!(modified, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_reuses_resolve_body_and_writes_file() {
        let url = serve(b"hello world".to_vec());
        let outcome = resolve_once(url);
        let dir = std::env::temp_dir().join(format!("qwget-gopeed-start-{}", std::process::id()));
        let target = dir.join("hello.bin");
        let progress = Arc::new(Progress::default());
        let result = start(
            outcome,
            &Config::default(),
            &target,
            progress.clone(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(result.downloaded, 11);
        assert_eq!(result.attempts, 1);
        assert_eq!(result.connections, 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"hello world");
        assert_eq!(progress.downloaded(), 11);
        assert_eq!(progress.total(), 11);
        let stats = progress.stats();
        assert_eq!(stats.connections.len(), 1);
        assert_eq!(stats.connections[0].downloaded, 11);
        assert_eq!(stats.connections[0].total, 11);
        assert!(stats.connections[0].completed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pacer_receives_written_bytes() {
        let progress = Progress::default();
        let seen = Arc::new(std::sync::Mutex::new(0u64));
        let sink = seen.clone();
        progress.set_pacer(Some(Arc::new(move |bytes| {
            *sink.lock().unwrap() += bytes;
        })));
        progress.pace(5);
        progress.pace(7);
        assert_eq!(*seen.lock().unwrap(), 12);
        progress.set_pacer(None);
        progress.pace(5);
        assert_eq!(*seen.lock().unwrap(), 12, "移除钩子后不再计数");
    }

    #[test]
    fn stats_averages_total_and_marks_terminal_connections() {
        let progress = Progress::default();
        progress.total.store(1000, Ordering::SeqCst);
        let first = progress.register_connection(100);
        let second = progress.register_connection(0);
        assert_eq!((first, second), (0, 1));
        progress.record_downloaded(first, 200);
        progress.record_downloaded(second, 50);
        progress.record_retry(second);
        progress.mark_completed(first);
        progress.mark_failed(second);

        let stats = progress.stats();
        assert_eq!(stats.connections.len(), 2);
        assert_eq!(stats.connections[0].downloaded, 300);
        assert_eq!(stats.connections[0].total, 500, "1000 / 2 上取整");
        assert!(stats.connections[0].completed);
        assert!(stats.connections[1].failed);
        assert_eq!(stats.connections[1].retry_times, 1);

        // 终态：未失败的连接一律视为完成（工作窃取后可能残留非终态）。
        progress.mark_completed(second);
        progress.finish();
        let stats = progress.stats();
        assert!(stats
            .connections
            .iter()
            .all(|connection| connection.completed));
    }

    #[test]
    fn stats_synthesizes_aggregate_connection_from_prefetch() {
        let progress = Progress::default();
        progress.total.store(4000, Ordering::SeqCst);
        progress.set_prefetched(400);
        let stats = progress.stats();
        assert_eq!(stats.connections.len(), 1, "无正式连接时用预取合成一条");
        assert_eq!(stats.connections[0].downloaded, 400);
        assert_eq!(stats.connections[0].total, 4000);
        assert!(!stats.connections[0].completed);

        // 预取已覆盖整份文件并成功收尾：聚合连接显示满额完成。
        progress.set_prefetched(4000);
        progress.finish();
        let stats = progress.stats();
        assert_eq!(stats.connections[0].downloaded, 4000);
        assert!(stats.connections[0].completed);
    }

    #[test]
    fn checksum_mismatch_fails_once_without_retry() {
        use std::sync::atomic::AtomicUsize;
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            while let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(10)) {
                counter.fetch_add(1, Ordering::SeqCst);
                // 明确拒绝 Range，走 Resolve 响应体复用 + 顺序流，请求数可确定。
                let response = Response::from_data(b"hello world".to_vec())
                    .with_header(Header::from_bytes("Accept-Ranges", "none").unwrap());
                let _ = request.respond(response);
            }
        });
        let outcome = resolve_once(address);
        let dir =
            std::env::temp_dir().join(format!("qwget-gopeed-checksum-{}", std::process::id()));
        let target = dir.join("hello.bin");
        let options = StartOptions {
            checksum: Some(ChecksumOption {
                algorithm: "md5".to_string(),
                expected: "deadbeef".to_string(),
            }),
        };
        let error = start_with_options(
            outcome,
            &Config::default(),
            &target,
            Arc::new(Progress::default()),
            Arc::new(AtomicBool::new(false)),
            &options,
        )
        .unwrap_err();
        assert!(error.checksum_failed, "校验失败要标记，避免同轮自动重试");
        assert!(
            error
                .message
                .starts_with("checksum mismatch: expected deadbeef"),
            "{}",
            error.message
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "校验失败不应触发整份重下");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incomplete_body_is_not_clean_eof() {
        assert!(ensure_complete(5, 12).is_err());
        assert!(ensure_complete(12, 12).is_ok());
        assert!(ensure_complete(100, 0).is_ok(), "未知长度流按 EOF 收尾");
    }
}
