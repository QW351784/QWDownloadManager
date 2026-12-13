//! 上游 `HttpDownloadJob.startDownload()` 的实际执行层：把调度计划变成线程，
//! 每个活动分片一个 `HttpPartDownloader`，共享同一个目标文件与停止标志。
//!
//! Kotlin 用协程作用域管理这些下载器；Rust 这里用一批 `std::thread` 并 join。
//! 动态切分在每批开始前由 `plan_download_parts` 决定，批次结束后合并分片进度。

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::connection::{AbError, HttpCredentials, HttpDownloaderClient, SpeedLimiter};
use super::destination::FileDestination;
use super::download_item::DownloadJobStatus;
use super::download_job::{HttpDownloadJob, PartSlot, SchedulePlan};
use super::http_part_downloader::HttpPartDownloader;
use super::part::{Parts, RangedPart};
use super::part_store::PartListFileStorage;
use super::speed::AbSpeedLimiter;

/// 上游 `activeDownloadScope` 的暂停/取消开关：可从任意线程触发。
#[derive(Clone, Debug)]
pub struct JobControl {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
}

impl JobControl {
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.stop.store(false, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
    }

    pub fn cancel(&self) {
        self.paused.store(false, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn is_canceled(&self) -> bool {
        self.stop.load(Ordering::SeqCst) && !self.paused.load(Ordering::SeqCst)
    }
}

pub struct AbJobRunner {
    pub job: HttpDownloadJob,
    pub client: Arc<dyn HttpDownloaderClient>,
    pub destination: FileDestination,
    pub max_connections: i64,
    pub min_part_size: i64,
    pub dynamic_part_creation: bool,
    pub stop: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    pub control: JobControl,
    pub store: Option<PartListFileStorage>,
    pub job_speed_limiter: Arc<AbSpeedLimiter>,
    pub speed_limiters: Vec<Arc<dyn SpeedLimiter>>,
    /// 作业级重试等待（上游 `delayForEachRetry = 3_000L`）。
    pub retry_delay: Duration,
    /// 分片下载器内部重试间隔（上游 `RetryDelay = 1_000L`）。
    pub part_retry_delay: Duration,
    /// 上游 `settings.maxDownloadRetryCount`，默认 0。
    pub max_job_retries: u32,
    /// 每批分片结束后上报总进度（字节数 + 当前分片快照）。
    pub progress: Option<Arc<dyn Fn(i64, Vec<RangedPart>) + Send + Sync>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunReport {
    pub completed: bool,
    pub paused: bool,
    pub parts: Vec<RangedPart>,
    pub errors: Vec<(i64, String)>,
}

impl AbJobRunner {
    pub fn new(
        job: HttpDownloadJob,
        client: Arc<dyn HttpDownloaderClient>,
        destination: FileDestination,
        max_connections: i64,
        min_part_size: i64,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let job_speed_limiter = Arc::new(AbSpeedLimiter::new(job.item.speed_limit));
        Self {
            job,
            client,
            destination,
            max_connections: max_connections.max(1),
            min_part_size: min_part_size.max(1),
            dynamic_part_creation: true,
            stop: stop.clone(),
            paused: paused.clone(),
            control: JobControl { stop, paused },
            store: None,
            job_speed_limiter,
            speed_limiters: Vec::new(),
            retry_delay: Duration::from_secs(3),
            part_retry_delay: super::http_part_downloader::RETRY_DELAY,
            max_job_retries: 0,
            progress: None,
        }
    }

    pub fn with_speed_limiters(mut self, speed_limiters: Vec<Arc<dyn SpeedLimiter>>) -> Self {
        self.speed_limiters = speed_limiters;
        self
    }

    pub fn with_progress_callback(
        mut self,
        progress: Arc<dyn Fn(i64, Vec<RangedPart>) + Send + Sync>,
    ) -> Self {
        self.progress = Some(progress);
        self
    }

    pub fn with_max_job_retries(mut self, retries: u32) -> Self {
        self.max_job_retries = retries;
        self
    }

    pub fn with_retry_delays(mut self, retry_delay: Duration, part_retry_delay: Duration) -> Self {
        self.retry_delay = retry_delay;
        self.part_retry_delay = part_retry_delay;
        self
    }

    /// 上游 `speedLimiter.bytesPerSecond(downloadItem.speedLimit)`：0 表示不限速。
    pub fn set_speed_limit(&mut self, bytes_per_second: i64) {
        self.job.item.speed_limit = bytes_per_second.max(0);
        self.job_speed_limiter
            .bytes_per_second(self.job.item.speed_limit);
    }

    pub fn control(&self) -> JobControl {
        self.control.clone()
    }

    pub fn with_parts_store(mut self, store: PartListFileStorage) -> Self {
        self.store = Some(store);
        self
    }

    /// 上游 `startDownload()` 的阻塞版：分批启动分片，直到全部完成、出错或被取消。
    pub fn run(&mut self) -> io::Result<RunReport> {
        let mut report = RunReport::default();
        if self.stop.load(Ordering::SeqCst) {
            if self.paused.load(Ordering::SeqCst) {
                self.mark_paused();
                report.paused = true;
            } else {
                self.job.status = DownloadJobStatus::Canceled {
                    message: "canceled".into(),
                    normal: true,
                };
                self.job.item.status = super::download_item::DownloadStatus::Paused;
            }
            return Ok(report);
        }
        self.stop.store(false, Ordering::SeqCst);
        if self.job.parts.is_empty() {
            if let Some(store) = &self.store {
                if let Some(Parts::Ranges { list }) = store.get_parts(self.job.item.id) {
                    self.job.restore_parts(list);
                }
            }
        }
        if self.job.supports_concurrent.is_none() {
            self.job
                .fetch_download_info(self.client.as_ref())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        }
        if self.job.parts.is_empty() {
            self.job
                .create_parts_if_not_created(self.min_part_size, self.max_connections as i32)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        }
        self.prepare_destination()?;
        if self.job.item.start_time.is_none() {
            self.job.item.start_time = Some(now_millis());
        }
        self.job.item.status = super::download_item::DownloadStatus::Downloading;

        let credentials: Arc<dyn HttpCredentials> = Arc::new(self.job.item.clone());
        let mut slots: Vec<PartSlot> = self
            .job
            .parts
            .iter()
            .cloned()
            .map(|part| PartSlot::new(part, self.min_part_size))
            .collect();

        let mut critical_error = false;
        for _ in 0..10_000 {
            if self.stop.load(Ordering::SeqCst) {
                if self.paused.load(Ordering::SeqCst) {
                    self.mark_paused();
                    report.paused = true;
                } else {
                    self.job.status = DownloadJobStatus::Canceled {
                        message: "canceled".into(),
                        normal: true,
                    };
                    self.job.item.status = super::download_item::DownloadStatus::Paused;
                }
                break;
            }
            self.job.status = DownloadJobStatus::Downloading;
            let plan: SchedulePlan = self.job.plan_download_parts(
                &mut slots,
                self.max_connections,
                self.dynamic_part_creation,
                self.min_part_size,
            );
            let batch = self.start_batch(&plan, &slots, credentials.clone());
            if batch.is_empty() {
                break;
            }

            for (from, part, result) in batch {
                if let Some(slot) = slots.iter_mut().find(|slot| slot.part_from() == from) {
                    slot.support.part = part;
                    slot.active = false;
                }
                if let Err(error) = result {
                    if !matches!(error, AbError::Cancelled) {
                        if matches!(error, AbError::Critical(_)) {
                            critical_error = true;
                        }
                        report.errors.push((from, error.to_string()));
                    }
                }
            }

            self.job.parts = slots.iter().map(|slot| slot.part().clone()).collect();
            if let Some(progress) = &self.progress {
                progress(self.job.downloaded_size(), self.job.parts.clone());
            }
            if let Some(store) = &self.store {
                let _ = self.job.save_parts_if_changed(store, self.job.item.id);
            }
            if self.job.parts.iter().all(RangedPart::is_completed) {
                self.job.status = DownloadJobStatus::Finished;
                self.job.item.status = super::download_item::DownloadStatus::Completed;
                self.job.item.complete_time = Some(now_millis());
                if let Some(store) = &self.store {
                    let _ = store.remove_parts(self.job.item.id);
                }
                report.completed = true;
                break;
            }
            if !report.errors.is_empty() {
                let first_error = report
                    .errors
                    .first()
                    .map(|(from, error)| format!("part {from}: {error}"))
                    .unwrap_or_else(|| "download failed".into());
                match self
                    .job
                    .retry_decision(false, critical_error, false, self.max_job_retries)
                {
                    super::download_job::RetryDecision::Retry => {
                        self.job.status = DownloadJobStatus::Retrying {
                            time_until_retry: self.retry_delay.as_millis().min(i64::MAX as u128)
                                as i64,
                        };
                        report.errors.clear();
                        critical_error = false;
                        for slot in &mut slots {
                            slot.active = false;
                            slot.injured = false;
                        }
                        if self.sleep_unless_stopped(self.retry_delay) {
                            if self.paused.load(Ordering::SeqCst) {
                                self.mark_paused();
                                report.paused = true;
                            } else {
                                self.job.status = DownloadJobStatus::Canceled {
                                    message: "canceled".into(),
                                    normal: true,
                                };
                                self.job.item.status = super::download_item::DownloadStatus::Paused;
                            }
                            break;
                        }
                        continue;
                    }
                    super::download_job::RetryDecision::Pause(reason) => {
                        self.job.status = DownloadJobStatus::Canceled {
                            message: format!("{first_error} ({reason})"),
                            normal: false,
                        };
                        self.job.item.status = super::download_item::DownloadStatus::Error;
                        break;
                    }
                }
            }
        }

        if report.completed {
            self.job.item.status = super::download_item::DownloadStatus::Completed;
            if self.job.item.complete_time.is_none() {
                self.job.item.complete_time = Some(now_millis());
            }
        }
        self.destination.flush()?;
        report.parts = self.job.parts.clone();
        Ok(report)
    }

    /// 作业级退避等待；返回 true 表示被暂停或取消打断。
    fn sleep_unless_stopped(&self, total: Duration) -> bool {
        let step = Duration::from_millis(50);
        let mut slept = Duration::ZERO;
        while slept < total {
            if self.stop.load(Ordering::SeqCst) {
                return true;
            }
            let now = (total - slept).min(step);
            thread::sleep(now);
            slept += now;
        }
        false
    }

    fn mark_paused(&mut self) {
        self.job.status = DownloadJobStatus::Canceled {
            message: "paused".into(),
            normal: true,
        };
        self.job.item.status = super::download_item::DownloadStatus::Paused;
    }

    /// 上游 `prepareDestination()` 的校验部分：文件不存在或长度不符时，
    /// 所有分片回到起点重下；否则保留已有进度。
    fn prepare_destination(&mut self) -> io::Result<()> {
        let length = self.job.item.content_length;
        if length <= 0 || length == super::download_item::LENGTH_UNKNOWN {
            return Ok(());
        }
        let actual = std::fs::metadata(self.destination.path())
            .map(|meta| meta.len() as i64)
            .unwrap_or(-1);
        if actual != length {
            for part in &mut self.job.parts {
                part.current = part.from;
                part.status = super::part::PartDownloadStatus::Idle;
            }
            if let Some(store) = &self.store {
                let _ = self.job.save_parts_if_changed(store, self.job.item.id);
            }
            self.destination.set_len(length as u64)?;
        }
        Ok(())
    }

    fn start_batch(
        &self,
        plan: &SchedulePlan,
        slots: &[PartSlot],
        credentials: Arc<dyn HttpCredentials>,
    ) -> Vec<(i64, RangedPart, Result<(), AbError>)> {
        let mut handles = Vec::new();
        for from in &plan.started {
            let Some(slot) = slots
                .iter()
                .find(|slot| slot.active && slot.part_from() == *from)
            else {
                continue;
            };
            let part = slot.part().clone();
            let from = *from;
            let client = self.client.clone();
            let destination = self.destination.clone();
            let stop = self.stop.clone();
            let credentials = credentials.clone();
            let min_part_size = self.min_part_size;
            let mut limiters = self.speed_limiters.clone();
            limiters.push(self.job_speed_limiter.clone());
            let part_retry_delay = self.part_retry_delay;
            handles.push(thread::spawn(move || {
                let mut downloader =
                    HttpPartDownloader::new(credentials, part, false, min_part_size, limiters);
                downloader.stop = stop;
                downloader.retry_delay = part_retry_delay;
                let result = downloader.download_with_retries(client.as_ref(), |offset| {
                    Ok(Box::new(destination.writer(offset)))
                });
                (from, downloader.part, result)
            }));
        }
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect()
    }

    pub fn cancel(&self) {
        self.control.cancel();
    }

    pub fn pause(&self) {
        self.control.pause();
    }

    pub fn resume(&self) {
        self.control.resume();
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ab::connection::{Connection, HttpCredentials};
    use crate::engines::ab::download_item::{DownloadStatus, HttpDownloadItem, LENGTH_UNKNOWN};
    use crate::engines::ab::response::HttpResponseInfo;
    use std::collections::HashMap;
    use std::io::{Cursor, Read};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct Credentials;
    impl HttpCredentials for Credentials {
        fn link(&self) -> &str {
            "http://example.com"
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
        unknown_length: bool,
    }

    impl HttpDownloaderClient for FakeClient {
        fn connect(
            &self,
            _credentials: &dyn HttpCredentials,
            from: i64,
            to: Option<i64>,
        ) -> Result<Connection, AbError> {
            let total = self.body.len() as i64;
            if self.unknown_length {
                let data = self.body[(from as usize).min(self.body.len())..].to_vec();
                return Ok(Connection {
                    source: Box::new(Cursor::new(data)),
                    content_length: -1,
                    response_info: HttpResponseInfo::new(
                        200,
                        "OK",
                        "http://example.com/file",
                        HashMap::new(),
                        HashMap::new(),
                    ),
                });
            }
            let end = to.unwrap_or(total - 1).min(total - 1);
            if from < 0 || from >= total || end < from {
                return Err(AbError::Critical("bad range".into()));
            }
            let data = self.body[from as usize..=end as usize].to_vec();
            let mut headers = HashMap::new();
            headers.insert(
                "content-range".to_string(),
                format!("bytes {from}-{end}/{total}"),
            );
            Ok(Connection {
                source: Box::new(Cursor::new(data)),
                content_length: end - from + 1,
                response_info: HttpResponseInfo::new(
                    206,
                    "Partial Content",
                    "http://example.com/file",
                    HashMap::new(),
                    headers,
                ),
            })
        }
    }

    struct SlowReader {
        inner: Cursor<Vec<u8>>,
        delay: Duration,
    }

    impl Read for SlowReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            thread::sleep(self.delay);
            self.inner.read(buf)
        }
    }

    struct SlowClient {
        body: Vec<u8>,
        delay: Duration,
    }

    impl HttpDownloaderClient for SlowClient {
        fn connect(
            &self,
            _credentials: &dyn HttpCredentials,
            from: i64,
            to: Option<i64>,
        ) -> Result<Connection, AbError> {
            let total = self.body.len() as i64;
            let end = to.unwrap_or(total - 1).min(total - 1);
            if from < 0 || from >= total || end < from {
                return Err(AbError::Critical("bad range".into()));
            }
            let data = self.body[from as usize..=end as usize].to_vec();
            let mut headers = HashMap::new();
            headers.insert(
                "content-range".to_string(),
                format!("bytes {from}-{end}/{total}"),
            );
            Ok(Connection {
                source: Box::new(SlowReader {
                    inner: Cursor::new(data),
                    delay: self.delay,
                }),
                content_length: end - from + 1,
                response_info: HttpResponseInfo::new(
                    206,
                    "Partial Content",
                    "http://example.com/file",
                    HashMap::new(),
                    headers,
                ),
            })
        }
    }

    struct FlakyClient {
        body: Vec<u8>,
        fail_until: usize,
        calls: AtomicUsize,
    }

    impl HttpDownloaderClient for FlakyClient {
        fn connect(
            &self,
            _credentials: &dyn HttpCredentials,
            from: i64,
            to: Option<i64>,
        ) -> Result<Connection, AbError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call <= self.fail_until {
                return Err(AbError::Network(format!("temporary failure {call}")));
            }
            let total = self.body.len() as i64;
            let end = to.unwrap_or(total - 1).min(total - 1);
            if from < 0 || from >= total || end < from {
                return Err(AbError::Critical("bad range".into()));
            }
            let data = self.body[from as usize..=end as usize].to_vec();
            let mut headers = HashMap::new();
            headers.insert(
                "content-range".to_string(),
                format!("bytes {from}-{end}/{total}"),
            );
            Ok(Connection {
                source: Box::new(Cursor::new(data)),
                content_length: end - from + 1,
                response_info: HttpResponseInfo::new(
                    206,
                    "Partial Content",
                    "http://example.com/file",
                    HashMap::new(),
                    headers,
                ),
            })
        }
    }

    fn item(length: i64) -> HttpDownloadItem {
        HttpDownloadItem {
            link: "http://example.com/file".into(),
            headers: None,
            username: None,
            password: None,
            download_page: None,
            user_agent: None,
            server_etag: None,
            id: 1,
            folder: ".".into(),
            name: "file.bin".into(),
            content_length: length,
            date_added: 0,
            start_time: None,
            complete_time: None,
            status: DownloadStatus::Added,
            preferred_connection_count: Some(4),
            speed_limit: 0,
            file_checksum: None,
        }
    }

    fn temp_file() -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("qw-ab-runner-{unique}.bin"))
    }

    #[test]
    fn downloads_all_parts_into_one_file() {
        let body: Vec<u8> = (0..64).collect();
        let path = temp_file();
        let destination = FileDestination::open(&path).unwrap();
        let mut job = HttpDownloadJob::new(item(body.len() as i64));
        job.supports_concurrent = Some(true);
        let mut runner = AbJobRunner::new(
            job,
            Arc::new(FakeClient {
                body: body.clone(),
                unknown_length: false,
            }),
            destination,
            4,
            4,
        );
        let report = runner.run().unwrap();
        assert!(report.completed, "{:?}", report.errors);
        assert!(report.parts.iter().all(RangedPart::is_completed));
        runner.destination.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
        assert_eq!(runner.job.status, DownloadJobStatus::Finished);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unknown_length_uses_one_blind_part() {
        let body = b"blind".to_vec();
        let path = temp_file();
        let destination = FileDestination::open(&path).unwrap();
        let mut job = HttpDownloadJob::new(item(LENGTH_UNKNOWN));
        job.supports_concurrent = Some(false);
        let mut runner = AbJobRunner::new(
            job,
            Arc::new(FakeClient {
                body: body.clone(),
                unknown_length: true,
            }),
            destination,
            4,
            4,
        );
        let report = runner.run().unwrap();
        assert!(report.completed, "{:?}", report.errors);
        runner.destination.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn pause_before_start_then_resume_completes() {
        let body: Vec<u8> = (0..16).collect();
        let path = temp_file();
        let destination = FileDestination::open(&path).unwrap();
        let mut job = HttpDownloadJob::new(item(body.len() as i64));
        job.supports_concurrent = Some(true);
        let mut runner = AbJobRunner::new(
            job,
            Arc::new(FakeClient {
                body: body.clone(),
                unknown_length: false,
            }),
            destination,
            2,
            4,
        );
        let control = runner.control();
        control.pause();
        let paused = runner.run().unwrap();
        assert!(paused.paused);
        assert!(!paused.completed);
        assert!(matches!(
            runner.job.status,
            DownloadJobStatus::Canceled { normal: true, .. }
        ));
        assert_eq!(runner.job.item.status, DownloadStatus::Paused);
        assert!(runner.job.item.start_time.is_none());

        control.resume();
        let report = runner.run().unwrap();
        assert!(report.completed, "{:?}", report.errors);
        assert_eq!(runner.job.item.status, DownloadStatus::Completed);
        assert!(runner.job.item.start_time.is_some());
        assert!(runner.job.item.complete_time.is_some());
        assert!(runner.job.item.complete_time >= runner.job.item.start_time);
        runner.destination.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn setting_speed_limit_updates_item_and_limiter() {
        let path = temp_file();
        let destination = FileDestination::open(&path).unwrap();
        let job = HttpDownloadJob::new(item(8));
        let mut runner = AbJobRunner::new(
            job,
            Arc::new(FakeClient {
                body: vec![0; 8],
                unknown_length: false,
            }),
            destination,
            1,
            2,
        );
        runner.set_speed_limit(4096);
        assert_eq!(runner.job.item.speed_limit, 4096);
        assert_eq!(runner.job_speed_limiter.bytes_per_second_value(), 4096);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn pause_mid_download_keeps_progress_and_resume_finishes() {
        let body: Vec<u8> = (0..(256 * 1024)).map(|index| (index % 251) as u8).collect();
        let path = temp_file();
        let destination = FileDestination::open(&path).unwrap();
        let mut job = HttpDownloadJob::new(item(body.len() as i64));
        job.supports_concurrent = Some(true);
        let mut runner = AbJobRunner::new(
            job,
            Arc::new(SlowClient {
                body: body.clone(),
                delay: Duration::from_millis(20),
            }),
            destination,
            4,
            4 * 1024,
        );
        let control = runner.control();
        let join = thread::spawn(move || {
            let report = runner.run().unwrap();
            (runner, report)
        });
        thread::sleep(Duration::from_millis(30));
        control.pause();
        let (mut runner, paused) = join.join().unwrap();
        assert!(paused.paused, "{:?}", paused.errors);
        assert!(!paused.completed);
        assert_eq!(runner.job.item.status, DownloadStatus::Paused);
        let downloaded: i64 = runner
            .job
            .parts
            .iter()
            .map(RangedPart::how_much_proceed)
            .sum();
        assert!(downloaded > 0, "pause should keep partial progress");

        control.resume();
        let report = runner.run().unwrap();
        assert!(report.completed, "{:?}", report.errors);
        runner.destination.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn job_level_retry_recovers_after_part_retries_are_exhausted() {
        let body: Vec<u8> = (0..32).collect();
        let path = temp_file();
        let destination = FileDestination::open(&path).unwrap();
        let mut job = HttpDownloadJob::new(item(body.len() as i64));
        job.supports_concurrent = Some(true);
        let client = Arc::new(FlakyClient {
            body: body.clone(),
            fail_until: 10,
            calls: AtomicUsize::new(0),
        });
        let mut runner = AbJobRunner::new(job, client.clone(), destination, 1, 4)
            .with_max_job_retries(1)
            .with_retry_delays(Duration::from_millis(1), Duration::from_millis(1));
        let report = runner.run().unwrap();
        assert!(report.completed, "{:?}", report.errors);
        assert!(client.calls.load(Ordering::SeqCst) >= 11);
        runner.destination.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn exhausted_job_retries_sets_error_status() {
        let path = temp_file();
        let destination = FileDestination::open(&path).unwrap();
        let mut job = HttpDownloadJob::new(item(16));
        job.supports_concurrent = Some(true);
        let client = Arc::new(FlakyClient {
            body: vec![0; 16],
            fail_until: usize::MAX,
            calls: AtomicUsize::new(0),
        });
        let mut runner = AbJobRunner::new(job, client, destination, 1, 4)
            .with_max_job_retries(0)
            .with_retry_delays(Duration::from_millis(1), Duration::from_millis(1));
        let report = runner.run().unwrap();
        assert!(!report.completed);
        assert!(!report.errors.is_empty());
        assert_eq!(runner.job.item.status, DownloadStatus::Error);
        assert!(matches!(
            runner.job.status,
            DownloadJobStatus::Canceled { normal: false, .. }
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn canceled_runner_stops_before_start() {
        let path = temp_file();
        let destination = FileDestination::open(&path).unwrap();
        let job = HttpDownloadJob::new(item(8));
        let mut runner = AbJobRunner::new(
            job,
            Arc::new(FakeClient {
                body: vec![0; 8],
                unknown_length: false,
            }),
            destination,
            2,
            2,
        );
        runner.cancel();
        let report = runner.run().unwrap();
        assert!(!report.completed);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn restores_saved_parts_and_clears_them_on_finish() {
        let body: Vec<u8> = (0..32).collect();
        let path = temp_file();
        let store_dir = path.with_extension("parts");
        let store = PartListFileStorage::new(&store_dir);
        let mut job = HttpDownloadJob::new(item(body.len() as i64));
        job.supports_concurrent = Some(true);
        job.parts = vec![RangedPart::new(0, Some(15)), RangedPart::new(16, Some(31))];
        store
            .set_parts(
                job.item.id,
                &Parts::Ranges {
                    list: job.parts.clone(),
                },
            )
            .unwrap();
        let destination = FileDestination::open(&path).unwrap();
        let restored_job = HttpDownloadJob::new(item(body.len() as i64));
        let mut runner = AbJobRunner::new(
            restored_job,
            Arc::new(FakeClient {
                body: body.clone(),
                unknown_length: false,
            }),
            destination,
            2,
            4,
        )
        .with_parts_store(store.clone());
        runner.job.supports_concurrent = Some(true);
        let report = runner.run().unwrap();
        assert!(report.completed, "{:?}", report.errors);
        assert!(store.get_parts(1).is_none());
        runner.destination.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir_all(store_dir);
    }

    #[test]
    fn invalid_existing_file_resets_parts_before_download() {
        let body: Vec<u8> = (0..32).collect();
        let path = temp_file();
        std::fs::write(&path, b"short").unwrap();
        let mut job = HttpDownloadJob::new(item(body.len() as i64));
        job.supports_concurrent = Some(true);
        job.parts = vec![RangedPart::new(0, Some(15)), RangedPart::new(16, Some(31))];
        job.parts[0].current = 8;
        job.parts[1].current = 20;
        let destination = FileDestination::open(&path).unwrap();
        let mut runner = AbJobRunner::new(
            job,
            Arc::new(FakeClient {
                body: body.clone(),
                unknown_length: false,
            }),
            destination,
            2,
            4,
        );
        let report = runner.run().unwrap();
        assert!(report.completed, "{:?}", report.errors);
        runner.destination.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
        let _ = std::fs::remove_file(path);
    }
}
