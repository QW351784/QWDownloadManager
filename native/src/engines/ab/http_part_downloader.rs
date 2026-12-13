//! 上游 `part/HttpPartDownloader.kt` 与 `part/PartDownloader.kt` 的核心状态机。
//!
//! Kotlin 版用 coroutine + 独立线程读响应体；Rust 这里保留同样的顺序：
//! `connectAndVerify` → 校验响应长度 → `copyDataSync` 按安全区读取。
//! 重试上限、退避、状态流转与上游一致。

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use super::connection::{
    apply_speed_limiters, AbError, Connection, DestWriter, HttpCredentials, HttpDownloaderClient,
    SpeedLimiter,
};
use super::part::{PartDownloadStatus, PartSplitSupport, RangedPart};

/// 上游 `PART_MAX_TRIES`。
pub const PART_MAX_TRIES: u32 = 10;
/// 上游 `RetryDelay = 1_000L`。
pub const RETRY_DELAY: Duration = Duration::from_secs(1);
/// Okio `DEFAULT_BUFFER_SIZE`。
const COPY_BUFFER_SIZE: usize = 8192;

/// 上游 `HttpPartDownloader`。
pub struct HttpPartDownloader {
    pub credentials: Arc<dyn HttpCredentials>,
    pub part: RangedPart,
    pub support: PartSplitSupport,
    pub strict_mode: bool,
    pub stop: Arc<AtomicBool>,
    pub tries: u32,
    pub last_error: Option<String>,
    pub speed_limiters: Vec<Arc<dyn SpeedLimiter>>,
    pub retry_delay: Duration,
}

impl HttpPartDownloader {
    pub fn new(
        credentials: Arc<dyn HttpCredentials>,
        part: RangedPart,
        strict_mode: bool,
        min_part_size: i64,
        speed_limiters: Vec<Arc<dyn SpeedLimiter>>,
    ) -> Self {
        Self {
            credentials,
            support: PartSplitSupport::new(part.clone(), min_part_size),
            part,
            strict_mode,
            stop: Arc::new(AtomicBool::new(false)),
            tries: 0,
            last_error: None,
            speed_limiters,
            retry_delay: RETRY_DELAY,
        }
    }

    fn sync_support_current(&mut self) {
        self.support.part.current = self.part.current;
    }

    fn sync_part_from_support(&mut self) {
        self.part = self.support.part.clone();
    }

    pub fn how_much_can_read(&mut self, max_allowed: i64) -> i64 {
        self.sync_support_current();
        self.support.how_much_can_read(Some(max_allowed), true)
    }

    pub fn can_be_split(&self) -> bool {
        self.support.can_split()
    }

    pub fn split_part(&mut self) -> Option<RangedPart> {
        self.sync_support_current();
        let right = self.support.split_part();
        self.sync_part_from_support();
        right
    }

    fn establish_connection(
        &self,
        client: &dyn HttpDownloaderClient,
        from: i64,
        to: Option<i64>,
    ) -> Result<Connection, AbError> {
        let connection = client.connect(self.credentials.as_ref(), from, to)?;
        connection.expect_success()?;
        let source = apply_speed_limiters(connection.source, &self.speed_limiters);
        Ok(Connection {
            source,
            content_length: connection.content_length,
            response_info: connection.response_info,
        })
    }

    /// 上游 `connectAndVerify()`：先校验 2xx，再校验响应长度与请求区间。
    ///
    /// 长度不一致时：
    /// - 严格模式只允许“Content-Range 起点等于请求起点”的服务器少给/多给，
    ///   因为后续会按需再请求；
    /// - 非严格模式同样会抛 `ServerPartIsNotTheSameAsWeExpectException`
    ///   （上游代码两个分支最终都把 `throw` 置为 true）。
    pub fn connect_and_verify(
        &mut self,
        client: &dyn HttpDownloaderClient,
    ) -> Result<Connection, AbError> {
        let part_copy = self.part.clone();
        let connection = self.establish_connection(client, part_copy.current, part_copy.to)?;
        if self.stop.load(Ordering::SeqCst) {
            connection.close();
            return Err(AbError::Cancelled);
        }

        let content_length = if connection.content_length == -1 {
            None
        } else {
            Some(connection.content_length)
        };
        if content_length != part_copy.remaining_length() {
            let mut should_throw = true;
            if self.strict_mode {
                if let Some(range) = connection
                    .response_info
                    .content_range()
                    .and_then(|value| value.range)
                {
                    if range.0 == part_copy.current {
                        should_throw = false;
                    }
                }
            }
            if should_throw {
                return Err(AbError::ServerPartMismatch {
                    start: part_copy.current,
                    end: part_copy.to,
                    expected_length: part_copy.remaining_length(),
                    actual_length: content_length,
                });
            }
        }
        Ok(connection)
    }

    /// 上游 `onFinish()`：盲分片先钉住末尾，再进入 Completed。
    pub fn on_finish(&mut self) {
        if self.part.is_blind() {
            self.part.set_blind_as_completed();
        }
        self.part.status = PartDownloadStatus::Completed;
        self.sync_support_current();
    }

    pub fn on_canceled(&mut self, error: impl Into<String>) {
        let message = error.into();
        self.last_error = Some(message.clone());
        self.part.status = PartDownloadStatus::Canceled(message);
    }

    /// 上游 `copyDataSync`：每次最多读 `howMuchCanRead` 允许的字节数。
    pub fn copy_data(
        &mut self,
        source: &mut dyn Read,
        writer: &mut dyn DestWriter,
    ) -> Result<(), AbError> {
        let mut buffer = [0u8; COPY_BUFFER_SIZE];
        let mut first_loop = true;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                self.on_canceled("cancelled");
                return Err(AbError::Cancelled);
            }
            self.sync_support_current();
            let allowed = self.how_much_can_read(COPY_BUFFER_SIZE as i64);
            let limit = COPY_BUFFER_SIZE.min(allowed.max(0) as usize);
            if allowed <= 0 {
                if self.part.is_completed() {
                    self.on_finish();
                    return Ok(());
                }
                self.on_canceled("it seems our part was split so we are canceled");
                return Err(AbError::Cancelled);
            }
            let read = source.read(&mut buffer[..limit])?;
            if read == 0 {
                self.on_finish();
                return Ok(());
            }
            writer.write(&buffer[..read])?;
            self.part.current += read as i64;
            if first_loop {
                self.tries = 0;
                self.part.status = PartDownloadStatus::ReceivingData;
                first_loop = false;
            }
        }
    }

    /// 一次完整尝试：建立连接、校验、拷贝。连接在返回前关闭。
    pub fn download_once(
        &mut self,
        client: &dyn HttpDownloaderClient,
        writer: &mut dyn DestWriter,
    ) -> Result<(), AbError> {
        self.part.status = PartDownloadStatus::Connecting;
        let mut connection = self.connect_and_verify(client)?;
        let result = self.copy_data(&mut connection.source, writer);
        connection.close();
        result
    }

    /// 上游 `PartDownloader.start()` 的阻塞版：最多 `PART_MAX_TRIES` 次，
    /// 普通错误退避后重试，取消/致命错误直接返回。
    pub fn download_with_retries(
        &mut self,
        client: &dyn HttpDownloaderClient,
        mut writer_factory: impl FnMut(i64) -> io::Result<Box<dyn DestWriter>>,
    ) -> Result<(), AbError> {
        self.tries = 0;
        self.last_error = None;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Err(AbError::Cancelled);
            }
            if self.tries >= PART_MAX_TRIES {
                let message = format!("this part {} have too many errors", self.part.from);
                self.on_canceled(message.clone());
                return Err(AbError::TooManyErrors {
                    tries: self.tries,
                    last: self.last_error.clone(),
                });
            }
            if self.tries > 0 {
                sleep_cancellable(self.retry_delay, &self.stop);
            }
            if self.part.is_completed() {
                self.on_finish();
                return Ok(());
            }
            let attempt = writer_factory(self.part.current)
                .map_err(AbError::Io)
                .and_then(|mut writer| self.download_once(client, writer.as_mut()));
            match attempt {
                Ok(()) => return Ok(()),
                Err(error) => {
                    self.tries += 1;
                    match &error {
                        AbError::Cancelled | AbError::Critical(_) => {
                            self.on_canceled(error.to_string());
                            return Err(error);
                        }
                        _ => {
                            self.on_canceled(error.to_string());
                            continue;
                        }
                    }
                }
            }
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn sleep_cancellable(total: Duration, stop: &AtomicBool) {
    let step = Duration::from_millis(50);
    let mut slept = Duration::ZERO;
    while slept < total {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let now = (total - slept).min(step);
        thread::sleep(now);
        slept += now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ab::connection::HttpDownloaderClient;
    use crate::engines::ab::response::HttpResponseInfo;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct Credentials;

    impl HttpCredentials for Credentials {
        fn link(&self) -> &str {
            "https://example.com/file.bin"
        }
        fn headers(&self) -> Option<&HashMap<String, String>> {
            None
        }
        fn username(&self) -> Option<&str> {
            None
        }
        fn password(&self) -> Option<&str> {
            None
        }
        fn download_page(&self) -> Option<&str> {
            None
        }
        fn user_agent(&self) -> Option<&str> {
            None
        }
    }

    struct FakeClient {
        body: Vec<u8>,
        content_length: i64,
        content_range: Option<String>,
    }

    impl HttpDownloaderClient for FakeClient {
        fn connect(
            &self,
            _credentials: &dyn HttpCredentials,
            _from: i64,
            _to: Option<i64>,
        ) -> Result<Connection, AbError> {
            let mut headers = HashMap::new();
            if let Some(range) = &self.content_range {
                headers.insert("content-range".into(), range.clone());
            }
            Ok(Connection {
                source: Box::new(io::Cursor::new(self.body.clone())),
                content_length: self.content_length,
                response_info: HttpResponseInfo::new(
                    206,
                    "Partial Content",
                    "https://example.com/file.bin",
                    HashMap::new(),
                    headers,
                ),
            })
        }
    }

    struct VecWriter(Arc<Mutex<Vec<u8>>>);

    impl DestWriter for VecWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(())
        }
    }

    fn part(from: i64, to: i64) -> RangedPart {
        RangedPart::new(from, Some(to))
    }

    #[test]
    fn downloads_full_part_and_marks_completed() {
        let client = FakeClient {
            body: b"hello".to_vec(),
            content_length: 5,
            content_range: Some("bytes 0-4/5".into()),
        };
        let mut downloader =
            HttpPartDownloader::new(Arc::new(Credentials), part(0, 4), true, 1, Vec::new());
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer_bytes = bytes.clone();
        downloader
            .download_with_retries(&client, move |_offset| {
                Ok(Box::new(VecWriter(writer_bytes.clone())))
            })
            .unwrap();
        assert_eq!(&*bytes.lock().unwrap(), b"hello");
        assert!(downloader.part.is_completed());
        assert_eq!(downloader.part.status, PartDownloadStatus::Completed);
    }

    #[test]
    fn rejects_range_that_starts_at_another_offset() {
        let client = FakeClient {
            body: b"0123456789".to_vec(),
            content_length: 10,
            content_range: Some("bytes 0-9/10".into()),
        };
        let mut downloader =
            HttpPartDownloader::new(Arc::new(Credentials), part(5, 9), true, 1, Vec::new());
        let error = downloader
            .connect_and_verify(&client)
            .err()
            .expect("must reject wrong range start");
        assert!(matches!(
            error,
            AbError::ServerPartMismatch {
                start: 5,
                expected_length: Some(5),
                actual_length: Some(10),
                ..
            }
        ));
    }

    #[test]
    fn accepts_short_range_when_start_matches_in_strict_mode() {
        let client = FakeClient {
            body: b"hello".to_vec(),
            content_length: 5,
            content_range: Some("bytes 0-4/10".into()),
        };
        let mut downloader =
            HttpPartDownloader::new(Arc::new(Credentials), part(0, 9), true, 1, Vec::new());
        assert!(downloader.connect_and_verify(&client).is_ok());
    }

    #[test]
    fn split_moves_part_end_and_returns_right_half() {
        let mut downloader =
            HttpPartDownloader::new(Arc::new(Credentials), part(0, 99), true, 10, Vec::new());
        assert!(downloader.can_be_split());
        let right = downloader.split_part().unwrap();
        assert_eq!(downloader.part.to, Some(49));
        assert_eq!(right.from, 50);
        assert_eq!(right.to, Some(99));
    }

    #[test]
    fn blind_part_is_pinned_on_finish() {
        let mut downloader = HttpPartDownloader::new(
            Arc::new(Credentials),
            RangedPart::new(0, None),
            true,
            1,
            Vec::new(),
        );
        downloader.part.current = 7;
        downloader.on_finish();
        assert_eq!(downloader.part.to, Some(6));
        assert!(downloader.part.is_completed());
    }

    #[test]
    fn retry_stops_after_max_tries() {
        struct FailingClient;
        impl HttpDownloaderClient for FailingClient {
            fn connect(
                &self,
                _credentials: &dyn HttpCredentials,
                _from: i64,
                _to: Option<i64>,
            ) -> Result<Connection, AbError> {
                Err(AbError::Io(io::Error::new(io::ErrorKind::Other, "boom")))
            }
        }
        let mut downloader =
            HttpPartDownloader::new(Arc::new(Credentials), part(0, 4), true, 1, Vec::new());
        downloader.retry_delay = Duration::ZERO;
        let result = downloader.download_with_retries(&FailingClient, |_| {
            Ok(Box::new(VecWriter(Arc::new(Mutex::new(Vec::new())))))
        });
        assert!(matches!(
            result,
            Err(AbError::TooManyErrors { tries: 10, .. })
        ));
    }
}
