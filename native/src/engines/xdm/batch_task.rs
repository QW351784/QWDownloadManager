//! 逐行移植自 XDM `downloaders/web/batch/BatchDownloaderTask.kt`：批量下载任务调度。
//! 每个条目写入批量目录中的分片文件，完成即改名为最终名；合并条目（视频轨 + 音频轨）先下载两条
//! 轨道到临时目录，再用 `Muxer` 合并进批量目录；写入失败（磁盘满/目录丢失）才终止整批。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::batch_models::{batch_part_name, BatchDownloadTaskInfo, BatchFile, BatchTaskContext};
use super::batch_retriever::{BatchFileListener, BatchFileRetriever};
use super::batch_state::{load_batch_state, save_batch_state};
use super::file_names::{
    get_extension, get_file_name_without_extension, get_name_from_content_disposition,
    sanitize_file_name,
};
use super::host::{DownloadHost, FinalInfo, PauseEvent, ProgressInfo};
use super::mime_types::fix_extension;
use super::models::{ChunkStatus, HeaderMap};
use super::mux_container::MuxContainer;
use super::muxer::Muxer;
use super::progress::{ProgressTracker, SegmentProgress};
use super::response::HttpResponseMeta;
use super::retriever::{XdmClientError, XdmHttpClient};
use super::retry::{DownloadClock, DownloadError};
use super::segment_probe::extension_of;
use super::speed::{CoreConfig, SpeedLimiter};
use super::streaming_task::is_out_of_space;

const SLOT: i64 = 1000;
const SAVE_INTERVAL_MS: i64 = 2000;
const COPY_BUFFER_BYTES: usize = 256 * 1024;

/// 合并器工厂：上游 `muxerFactory: (() -> Muxer)?`，每个合并条目取一个新实例以便并行合并。
pub type MuxerFactory = Arc<dyn Fn() -> Arc<dyn Muxer> + Send + Sync>;

/// 上游 `CoreConfig` 中批量任务使用到的配置项。
#[derive(Clone, Copy, Debug)]
pub struct BatchTaskConfig {
    /// 全局同时连接/分段数，`max_piece <= 0` 时作为批量并发文件数。
    pub max_segments: i32,
    /// 连续停滞网络错误的重试上限（`PartRetry`）。
    pub max_retries: u32,
    /// 限速配置。
    pub speed: CoreConfig,
}

impl Default for BatchTaskConfig {
    fn default() -> Self {
        Self {
            max_segments: 8,
            max_retries: 3,
            speed: CoreConfig::default(),
        }
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

struct PoolInner {
    queue: Mutex<VecDeque<Job>>,
    wake: Condvar,
    stopped: AtomicBool,
}

/// 固定大小线程池：对应上游 `Executors.newFixedThreadPool(n)`，`shutdown_now` 丢弃排队任务。
struct ThreadPool {
    inner: Arc<PoolInner>,
}

impl ThreadPool {
    fn new(size: usize) -> Self {
        let inner = Arc::new(PoolInner {
            queue: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
            stopped: AtomicBool::new(false),
        });
        for index in 0..size.max(1) {
            let worker_inner = inner.clone();
            let _ = thread::Builder::new()
                .name(format!("xdm-batch-{index}"))
                .spawn(move || loop {
                    let job = {
                        let mut queue =
                            worker_inner.queue.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if worker_inner.stopped.load(Ordering::SeqCst) {
                                break None;
                            }
                            if let Some(job) = queue.pop_front() {
                                break Some(job);
                            }
                            queue = worker_inner
                                .wake
                                .wait(queue)
                                .unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    match job {
                        Some(job) => job(),
                        None => break,
                    }
                });
        }
        Self { inner }
    }

    fn submit<F: FnOnce() + Send + 'static>(&self, job: F) -> bool {
        let mut queue = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        if self.inner.stopped.load(Ordering::SeqCst) {
            return false;
        }
        queue.push_back(Box::new(job));
        self.inner.wake.notify_one();
        true
    }

    fn shutdown_now(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        let mut queue = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.clear();
        self.inner.wake.notify_all();
    }
}

/// 上游 `CountDownLatch.await(200, MILLISECONDS)` 的等价实现。
struct CountLatch {
    count: Mutex<usize>,
    wake: Condvar,
}

impl CountLatch {
    fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            count: Mutex::new(count),
            wake: Condvar::new(),
        })
    }

    fn count_down(&self) {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        if *count > 0 {
            *count -= 1;
            if *count == 0 {
                self.wake.notify_all();
            }
        }
    }

    /// 对应 `latch.await(timeout, MILLISECONDS)`：归零返回 true，超时返回 false。
    fn wait_timeout(&self, timeout: Duration) -> bool {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        if *count == 0 {
            return true;
        }
        let (guard, _) = self
            .wake
            .wait_timeout(count, timeout)
            .unwrap_or_else(|e| e.into_inner());
        count = guard;
        *count == 0
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

enum RenameError {
    TargetExists,
    Io,
}

fn rename_no_replace(src: &Path, dst: &Path) -> Result<(), RenameError> {
    if dst.exists() {
        return Err(RenameError::TargetExists);
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(RenameError::TargetExists)
        }
        Err(_) => Err(RenameError::Io),
    }
}

fn copy_file_contents(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut input = fs::File::open(src)?;
    let mut output = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dst)?;
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            return Ok(());
        }
        output.write_all(&buffer[..n])?;
    }
}

fn merge_guarded(task: &Arc<BatchDownloaderTask>, file: &Arc<BatchFile>) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.merge(file)));
    if result.is_err() {
        task.settle(
            file,
            ChunkStatus::Failed,
            Some(DownloadError::InternalError),
        );
    }
}

/// 上游 `BatchDownloaderTask`：`BatchDownloadTaskInfo` 的执行器与 `BatchFileListener`。
pub struct BatchDownloaderTask {
    task: BatchDownloadTaskInfo,
    http: Arc<dyn XdmHttpClient>,
    host: Arc<dyn DownloadHost>,
    config_dir: String,
    config: BatchTaskConfig,
    muxer_factory: Option<MuxerFactory>,
    context: BatchTaskContext,
    folder: PathBuf,
    track_folder: Option<PathBuf>,
    active_muxers: Mutex<Vec<Arc<dyn Muxer>>>,
    latch: Mutex<Option<Arc<CountLatch>>>,
    executor: ThreadPool,
    stop_flag: Arc<AtomicBool>,
    start_requested: AtomicBool,
    stop_requested: AtomicBool,
    fatal_error: Mutex<Option<DownloadError>>,
    progress_tracker: ProgressTracker,
    throttle: SpeedLimiter,
    total_downloaded: AtomicI64,
    finished: AtomicI32,
    failed: AtomicI32,
    skipped: AtomicI32,
    save_lock: Mutex<()>,
    dirty: AtomicBool,
    last_save: AtomicI64,
    taken_names: Mutex<HashSet<String>>,
    clock: Arc<DownloadClock>,
}

impl Drop for BatchDownloaderTask {
    fn drop(&mut self) {
        self.executor.shutdown_now();
    }
}

impl BatchDownloaderTask {
    pub fn new(
        task: BatchDownloadTaskInfo,
        http: Arc<dyn XdmHttpClient>,
        host: Arc<dyn DownloadHost>,
        config_dir: String,
        config: BatchTaskConfig,
        muxer_factory: Option<MuxerFactory>,
    ) -> Self {
        let context = load_batch_state(task.id, &config_dir)
            .ok()
            .filter(|context| context.files.len() == task.items.len())
            .unwrap_or_else(|| BatchTaskContext {
                id: task.id,
                batch_folder: task.batch_folder(),
                files: (0..task.items.len())
                    .map(|index| Arc::new(BatchFile::new(index as i32)))
                    .collect(),
            });
        // 合并条目必须拥有两条轨道，包括没有轨道尾段的旧状态。
        for file in &context.files {
            if let Some(item) = task.items.get(file.index as usize) {
                if item.merged() && !file.merged() {
                    file.set_tracks(
                        Arc::new(BatchFile::new(file.index)),
                        Arc::new(BatchFile::new(file.index)),
                    );
                }
            }
        }
        let folder = PathBuf::from(&context.batch_folder);
        let track_folder = task.track_folder().map(PathBuf::from);
        let mut taken_names: HashSet<String> = HashSet::new();
        for file in &context.files {
            let name = file
                .final_name()
                .or_else(|| {
                    task.items
                        .get(file.index as usize)
                        .map(|item| item.file_name.clone())
                })
                .unwrap_or_default();
            taken_names.insert(name.to_lowercase());
        }
        let worker_count = if task.max_piece > 0 {
            task.max_piece as usize
        } else {
            config.max_segments.max(1) as usize
        };
        Self {
            task,
            http,
            host,
            config_dir,
            config,
            muxer_factory,
            context,
            folder,
            track_folder,
            active_muxers: Mutex::new(Vec::new()),
            latch: Mutex::new(None),
            executor: ThreadPool::new(worker_count),
            stop_flag: Arc::new(AtomicBool::new(false)),
            start_requested: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            fatal_error: Mutex::new(None),
            progress_tracker: ProgressTracker::new(false),
            throttle: SpeedLimiter::new(config.speed),
            total_downloaded: AtomicI64::new(0),
            finished: AtomicI32::new(0),
            failed: AtomicI32::new(0),
            skipped: AtomicI32::new(0),
            save_lock: Mutex::new(()),
            dirty: AtomicBool::new(false),
            last_save: AtomicI64::new(0),
            taken_names: Mutex::new(taken_names),
            clock: Arc::new(DownloadClock::new()),
        }
    }

    pub fn context(&self) -> &BatchTaskContext {
        &self.context
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn clock(&self) -> Arc<DownloadClock> {
        self.clock.clone()
    }

    /// 上游 `start()`：只能启动一次，在后台线程执行 `download()`。
    pub fn start(self: &Arc<Self>) {
        if self
            .start_requested
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        self.clock.start_run();
        let this = self.clone();
        let _ = thread::Builder::new()
            .name(format!("xdm-batch-task-{}", self.task.id))
            .spawn(move || this.download());
    }

    pub fn resume(self: &Arc<Self>) {
        self.start();
    }

    /// 上游 `stop()`：置停止标记、停合并器、关闭线程池与 HTTP 客户端、限速关闭、保存状态并
    /// 通知暂停；独立线程避免阻塞调用方。
    pub fn stop(self: &Arc<Self>) {
        if self
            .stop_requested
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let this = self.clone();
        let _ = thread::Builder::new()
            .name(format!("xdm-batch-stop-{}", self.task.id))
            .spawn(move || {
                this.stop_flag.store(true, Ordering::SeqCst);
                let muxers: Vec<Arc<dyn Muxer>> = this
                    .active_muxers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                for muxer in muxers {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| muxer.stop()));
                }
                this.executor.shutdown_now();
                // 关闭客户端同时打断在途读取。
                this.http.close();
                this.throttle.disable();
                this.save_state();
                this.host
                    .on_download_paused(this.task.id, PauseEvent::PausedByUser);
            });
    }

    /// 上游 `deleteTemp()`：删除未完成的分片文件与合并条目的轨道；已完成文件保留。
    pub fn delete_temp(&self) {
        delete_batch_part_files(&self.context.batch_folder);
        delete_batch_tracks(&self.task);
    }

    fn download(self: &Arc<Self>) {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.download_inner()));
        if result.is_err() && !self.stop_requested.load(Ordering::SeqCst) {
            self.host
                .on_download_failed(self.task.id, DownloadError::InternalError);
        }
        self.executor.shutdown_now();
        self.http.close();
    }

    fn download_inner(self: &Arc<Self>) {
        self.host.on_download_activated(self.task.id);
        if !self.host.prepare_for_writing(&self.folder) {
            eprintln!(
                "[xdm] Unable to write in batch folder {}",
                self.folder.display()
            );
            self.host
                .on_download_failed(self.task.id, DownloadError::OutputWriteError);
            return;
        }
        let merged_pending = self
            .context
            .files
            .iter()
            .any(|file| file.merged() && file.status() != ChunkStatus::Finished);
        if merged_pending {
            let ready = match &self.track_folder {
                Some(dir) => dir.is_dir() || fs::create_dir_all(dir).is_ok(),
                None => false,
            };
            if !ready {
                eprintln!("[xdm] Unable to create track folder");
                self.host
                    .on_download_failed(self.task.id, DownloadError::DiskSpaceError);
                return;
            }
        }
        // 重新启动会重试所有未完成（包括上次失败）的文件；Skipped（无内容）不再请求。
        for file in &self.context.files {
            if !file.settled() {
                let mut all = Vec::with_capacity(3);
                all.push(file.clone());
                all.extend(file.tracks());
                for entry in all {
                    if entry.status() != ChunkStatus::Finished {
                        entry.set_status(ChunkStatus::Ready);
                        entry.set_error(None);
                    }
                }
            }
        }
        self.finished
            .store(self.context.finished_count(), Ordering::SeqCst);
        self.skipped
            .store(self.context.skipped_count(), Ordering::SeqCst);
        let downloaded: i64 = self.context.files.iter().map(|file| file.bytes()).sum();
        self.total_downloaded.store(downloaded, Ordering::SeqCst);
        self.save_state();

        let pending: Vec<Arc<BatchFile>> = self
            .context
            .files
            .iter()
            .filter(|file| !file.settled())
            .cloned()
            .collect();
        let latch = CountLatch::new(pending.len());
        *self.latch.lock().unwrap_or_else(|e| e.into_inner()) = Some(latch.clone());
        for file in pending {
            if file.merged() {
                self.start_merged(&file);
            } else {
                let listener: Arc<dyn BatchFileListener> = self.clone();
                let retriever = self.make_retriever(&file, listener);
                let wait = latch.clone();
                let _ = self.executor.submit(move || {
                    retriever.run();
                    wait.count_down();
                });
            }
        }
        loop {
            let done = latch.wait_timeout(Duration::from_millis(200));
            if done || self.stop_flag.load(Ordering::SeqCst) {
                break;
            }
        }
        if self.stop_requested.load(Ordering::SeqCst) {
            return; // stop() 会保存状态并上报暂停
        }
        let fatal = *self.fatal_error.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(error) = fatal {
            self.save_state();
            self.throttle.disable();
            self.host.on_download_failed(self.task.id, error);
            return;
        }
        if self.stop_flag.load(Ordering::SeqCst) {
            return;
        }
        self.complete();
    }

    fn complete(&self) {
        self.throttle.disable();
        if let Some(dir) = &self.track_folder {
            // 只在每次合并都已清理轨道后（目录已空）才会成功删除。
            let _ = fs::remove_dir(dir);
        }
        self.save_state();
        let size: i64 = self
            .context
            .files
            .iter()
            .filter(|file| file.status() == ChunkStatus::Finished)
            .map(|file| file.downloaded.load(Ordering::SeqCst))
            .sum();
        let failed_files = self.context.failed_count();
        eprintln!(
            "[xdm] Batch {} done: {} finished, {} skipped, {} failed",
            self.task.id,
            self.context.finished_count(),
            self.context.skipped_count(),
            failed_files
        );
        self.report_progress(0, true);
        self.host.on_download_success(&FinalInfo {
            id: self.task.id,
            file_size: size,
            final_file_name: self.task.name.clone(),
            final_output_folder: self.task.folder.clone(),
            failed_files,
            note: None,
            note_detail: None,
        });
    }

    fn make_retriever(
        &self,
        file: &Arc<BatchFile>,
        listener: Arc<dyn BatchFileListener>,
    ) -> BatchFileRetriever {
        let item = &self.task.items[file.index as usize];
        let cookie = if item.cookie_group >= 0 {
            self.task.cookies.get(item.cookie_group as usize).cloned()
        } else {
            None
        };
        BatchFileRetriever::new(
            file.clone(),
            item.url.clone(),
            self.folder.join(batch_part_name(file.index)),
            self.http.clone(),
            self.task.headers.clone(),
            cookie,
            self.stop_flag.clone(),
            self.config.max_retries,
            listener,
            self.clock.clone(),
        )
    }

    fn name_of(&self, file: &BatchFile) -> String {
        file.final_name().unwrap_or_else(|| {
            self.task
                .items
                .get(file.index as usize)
                .map(|item| item.file_name.clone())
                .unwrap_or_default()
        })
    }

    // ---- 合并条目 ----

    fn track_file(&self, file: &BatchFile, track: &Arc<BatchFile>) -> PathBuf {
        let is_audio = file
            .audio()
            .map(|audio| Arc::ptr_eq(&audio, track))
            .unwrap_or(false);
        let dir = self.track_folder.clone().unwrap_or_default();
        dir.join(format!(
            "{}.{}",
            file.index,
            if is_audio { "audio" } else { "video" }
        ))
    }

    /// 上游 `startMerged(f)`：下载尚未完成的轨道；两条都已完成时直接合并。
    fn start_merged(self: &Arc<Self>, file: &Arc<BatchFile>) {
        file.set_status(ChunkStatus::Downloading);
        let waiting: Vec<Arc<BatchFile>> = file
            .tracks()
            .into_iter()
            .filter(|track| track.status() != ChunkStatus::Finished)
            .collect();
        if waiting.is_empty() {
            let this = self.clone();
            let target = file.clone();
            let _ = self.executor.submit(move || merge_guarded(&this, &target));
            return;
        }
        let left = Arc::new(AtomicI32::new(waiting.len() as i32));
        let Some(item) = self.task.items.get(file.index as usize).cloned() else {
            self.settle(
                file,
                ChunkStatus::Failed,
                Some(DownloadError::InternalError),
            );
            return;
        };
        let cookie = if item.cookie_group >= 0 {
            self.task.cookies.get(item.cookie_group as usize).cloned()
        } else {
            None
        };
        for track in waiting {
            let is_audio = file
                .audio()
                .map(|audio| Arc::ptr_eq(&audio, &track))
                .unwrap_or(false);
            let url = if is_audio {
                item.audio_url.clone().unwrap_or_default()
            } else {
                item.url.clone()
            };
            let listener: Arc<dyn BatchFileListener> = Arc::new(TrackListener {
                task: self.clone(),
                item: file.clone(),
                left: left.clone(),
            });
            let retriever = BatchFileRetriever::new(
                track.clone(),
                url,
                self.track_file(file, &track),
                self.http.clone(),
                self.task.headers.clone(),
                cookie.clone(),
                self.stop_flag.clone(),
                self.config.max_retries,
                listener,
                self.clock.clone(),
            );
            let _ = self.executor.submit(move || retriever.run());
        }
    }

    /// 上游 `merge(f)`：合并两条轨道到批量目录分片文件，再走普通改名收尾。
    fn merge(&self, file: &Arc<BatchFile>) {
        if self.stop_flag.load(Ordering::SeqCst) || file.status() != ChunkStatus::Downloading {
            return;
        }
        let Some(factory) = &self.muxer_factory else {
            eprintln!(
                "[xdm] Batch {}: no muxer for merged item {}",
                self.task.id, file.index
            );
            self.settle(
                file,
                ChunkStatus::Failed,
                Some(DownloadError::InternalError),
            );
            return;
        };
        let muxer = factory();
        let (Some(video), Some(audio)) = (file.video(), file.audio()) else {
            self.settle(
                file,
                ChunkStatus::Failed,
                Some(DownloadError::InternalError),
            );
            return;
        };
        let part = self.folder.join(batch_part_name(file.index));
        file.set_merging(true);
        self.report_progress(0, false);
        let video_path = self.track_file(file, &video);
        let audio_path = self.track_file(file, &audio);
        let track_dir = self.track_folder.clone().unwrap_or_default();
        self.active_muxers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(muxer.clone());
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            muxer.mux_two_files(
                &video_path.to_string_lossy(),
                &audio_path.to_string_lossy(),
                &part,
                &mut |_| {},
                &track_dir.to_string_lossy(),
            )
        }))
        .unwrap_or(false);
        self.active_muxers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|active| !Arc::ptr_eq(active, &muxer));
        file.set_merging(false);
        if self.stop_flag.load(Ordering::SeqCst) {
            // 两条轨道保留，下次启动重新合并。
            let _ = fs::remove_file(&part);
            return;
        }
        let mut container = muxer.output_container();
        let mut audio_beside: Option<PathBuf> = None;
        if !ok {
            let _ = fs::remove_file(&part);
            if is_out_of_space(muxer.last_error().as_deref()) {
                self.settle(
                    file,
                    ChunkStatus::Failed,
                    Some(DownloadError::DiskSpaceError),
                );
                return;
            }
            // 不丢数据：视频轨作为条目本身，音频轨放在旁边。
            if let Err(error) = copy_file_contents(&video_path, &part) {
                let _ = fs::remove_file(&part);
                let message = error.to_string();
                let mapped = if is_out_of_space(Some(&message)) {
                    DownloadError::DiskSpaceError
                } else {
                    DownloadError::InternalError
                };
                self.settle(file, ChunkStatus::Failed, Some(mapped));
                return;
            }
            container = Some(extension_of(&video_path));
            audio_beside = Some(audio_path.clone());
            eprintln!(
                "[xdm] Batch {}: item {} couldn't be merged ({}); kept as two files",
                self.task.id,
                file.index,
                muxer.last_error().unwrap_or_default()
            );
        }
        if let Some(container) = container {
            let mut taken = self.taken_names.lock().unwrap_or_else(|e| e.into_inner());
            let current = self.name_of(file);
            let wanted = MuxContainer::with_extension(&current, &container);
            if !wanted.to_lowercase().eq(&current.to_lowercase()) {
                taken.remove(&current.to_lowercase());
                let unique = self.unique_name_locked(&mut taken, &wanted);
                file.set_final_name(Some(unique.clone()));
                taken.insert(unique.to_lowercase());
                self.dirty.store(true, Ordering::SeqCst);
            }
        }
        let size = fs::metadata(&part)
            .map(|meta| meta.len() as i64)
            .unwrap_or(0);
        if let Some(error) = self.on_complete(file) {
            self.settle(file, ChunkStatus::Failed, Some(error));
            return;
        }
        if let Some(audio_path) = audio_beside {
            self.publish_beside(file, &audio_path);
        }
        file.length.store(size, Ordering::SeqCst);
        file.downloaded.store(size, Ordering::SeqCst);
        for track in file.tracks() {
            let _ = fs::remove_file(self.track_file(file, &track));
        }
        self.settle(file, ChunkStatus::Finished, None);
    }

    /// 上游 `publishBeside(f, audio)`：无法合并的音频轨写成 `<条目名>.audio.<ext>` 放在旁边。
    fn publish_beside(&self, file: &BatchFile, audio: &Path) {
        let name = {
            let mut taken = self.taken_names.lock().unwrap_or_else(|e| e.into_inner());
            let wanted = format!(
                "{}.audio.{}",
                get_file_name_without_extension(&self.name_of(file)),
                extension_of(audio)
            );
            let unique = self.unique_name_locked(&mut taken, &wanted);
            taken.insert(unique.to_lowercase());
            unique
        };
        if let Err(error) = copy_file_contents(audio, &self.folder.join(&name)) {
            eprintln!(
                "[xdm] Batch {}: couldn't write the audio of item {} beside it: {error}",
                self.task.id, file.index
            );
        }
    }

    /// 上游 `settle(f, status, error?)`：合并条目只结算一次并释放 latch。
    fn settle(&self, file: &Arc<BatchFile>, status: ChunkStatus, error: Option<DownloadError>) {
        if !file.compare_and_set_status(ChunkStatus::Downloading, status) {
            return;
        }
        file.set_error(error);
        self.on_done(file);
        if let Some(latch) = self.latch.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            latch.count_down();
        }
    }

    /// 上游 `uniqueName(name)`，要求调用方已持有 `takenNames` 锁：返回 `name` 或
    /// `name_1.ext`、`name_2.ext`…（首个未被占用且磁盘上不存在的名字）。
    fn unique_name_locked(&self, taken: &mut HashSet<String>, name: &str) -> String {
        let base = get_file_name_without_extension(name);
        let ext = get_extension(name).unwrap_or_default();
        let mut candidate = name.to_string();
        let mut n = 0u32;
        while taken.contains(&candidate.to_lowercase()) || self.folder.join(&candidate).exists() {
            n += 1;
            candidate = format!("{base}_{n}{ext}");
        }
        candidate
    }
}

impl BatchFileListener for BatchDownloaderTask {
    fn on_connected(&self, file: &Arc<BatchFile>, response: &HttpResponseMeta) {
        let part = self.folder.join(batch_part_name(file.index));
        if !part.exists() {
            let _ = OpenOptions::new().create(true).write(true).open(&part);
        }
        file.set_server_modified(response.last_modified_millis);
        if file.final_name().is_some() {
            return;
        }
        let Some(item) = self.task.items.get(file.index as usize) else {
            return;
        };
        let mut name = item.file_name.clone();
        let from_server = if item.name_from_page {
            None
        } else {
            get_name_from_content_disposition(response.content_disposition.as_deref())
                .and_then(|value| sanitize_file_name(Some(&value)))
        };
        let wanted = fix_extension(
            from_server.as_deref().unwrap_or(&name),
            response.content_type.as_deref(),
            from_server.is_none() && !item.name_from_page,
        );
        if !wanted.to_lowercase().eq(&name.to_lowercase()) {
            let mut taken = self.taken_names.lock().unwrap_or_else(|e| e.into_inner());
            taken.remove(&name.to_lowercase());
            name = self.unique_name_locked(&mut taken, &wanted);
            taken.insert(name.to_lowercase());
        }
        file.set_final_name(Some(name));
        self.dirty.store(true, Ordering::SeqCst);
    }

    fn on_complete(&self, file: &Arc<BatchFile>) -> Option<DownloadError> {
        let part = batch_part_name(file.index);
        let mut taken = self.taken_names.lock().unwrap_or_else(|e| e.into_inner());
        for _ in 0..3 {
            let mut name = self.name_of(file);
            // 名字被别的东西（不是本批）占用：绝不覆盖。
            if self.folder.join(&name).exists() {
                taken.remove(&name.to_lowercase());
                name = self.unique_name_locked(&mut taken, &name);
                taken.insert(name.to_lowercase());
            }
            match rename_no_replace(&self.folder.join(&part), &self.folder.join(&name)) {
                Ok(()) => {
                    if self.config.speed.get_server_time {
                        if let Some(millis) = file.server_modified() {
                            let _ = super::host::set_file_mtime_millis(
                                &self.folder.join(&name),
                                millis,
                            );
                        }
                    }
                    file.set_final_name(Some(name));
                    self.dirty.store(true, Ordering::SeqCst);
                    return None;
                }
                Err(RenameError::TargetExists) => {
                    file.set_final_name(Some(name.clone()));
                    eprintln!("[xdm] {name} appeared while renaming, trying another name");
                }
                Err(RenameError::Io) => {
                    return Some(DownloadError::OutputWriteError);
                }
            }
        }
        Some(DownloadError::OutputWriteError)
    }

    fn on_bytes(&self, file: &Arc<BatchFile>, count: i64) {
        let _ = file;
        let total = self.total_downloaded.fetch_add(count, Ordering::SeqCst) + count;
        self.report_progress(count, false);
        self.throttle.throttle_if_needed(total);
    }

    fn on_done(&self, file: &Arc<BatchFile>) {
        match file.status() {
            ChunkStatus::Finished => {
                self.finished.fetch_add(1, Ordering::SeqCst);
            }
            ChunkStatus::Skipped => {
                self.skipped.fetch_add(1, Ordering::SeqCst);
            }
            ChunkStatus::Failed => {
                self.failed.fetch_add(1, Ordering::SeqCst);
                let error = file.error();
                if matches!(
                    error,
                    Some(DownloadError::DiskSpaceError | DownloadError::OutputWriteError)
                ) {
                    // 其它文件也会同样失败：停止整批。
                    let mut fatal = self.fatal_error.lock().unwrap_or_else(|e| e.into_inner());
                    if fatal.is_none() {
                        *fatal = error;
                        self.stop_flag.store(true, Ordering::SeqCst);
                        self.executor.shutdown_now();
                    }
                }
            }
            _ => {}
        }
        self.dirty.store(true, Ordering::SeqCst);
        self.report_progress(0, false);
    }
}

impl BatchDownloaderTask {
    /// 上游 `reportProgress(count, final)`：`final` 为真时立即上报并让所有连接槽位显示完成。
    fn report_progress(&self, count: i64, final_: bool) {
        let total = self.context.files.len() as i32;
        // 跳过的文件也算完成：本来就没有内容要下。
        let done = self.finished.load(Ordering::SeqCst) + self.skipped.load(Ordering::SeqCst);
        let failed_now = self.failed.load(Ordering::SeqCst);
        let percent = if total == 0 {
            100.0
        } else {
            (done + failed_now) as f32 * 100.0 / total as f32
        };
        if !self.progress_tracker.update_progress(count, None, percent) && !final_ {
            return;
        }
        let segments: Vec<SegmentProgress> = self
            .context
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let len = file.size();
                let fraction = if file.settled() || file.merging() {
                    1.0
                } else if len > 0 {
                    (file.bytes() as f64 / len as f64).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let status = file.status();
                SegmentProgress {
                    start: index as i64 * SLOT,
                    length: SLOT,
                    downloaded: (fraction * SLOT as f64) as i64,
                    id: index as i64,
                    status,
                    live: status == ChunkStatus::Downloading,
                    bytes: file.bytes(),
                }
            })
            .collect();
        let slots = if final_ {
            self.progress_tracker.finish_slots(&segments)
        } else {
            self.progress_tracker.slots_for(&segments)
        };
        self.host.on_download_progress(&ProgressInfo {
            id: self.task.id,
            progress: self.progress_tracker.progress(),
            speed: self.progress_tracker.download_speed(),
            eta: self.progress_tracker.eta(),
            downloaded: self.total_downloaded.load(Ordering::SeqCst),
            segments,
            slots,
            files_done: done,
            failed_files: failed_now,
            files_total: total,
            retry_at: 0,
            total_size: None,
        });
        if self.dirty.load(Ordering::SeqCst)
            && now_millis() - self.last_save.load(Ordering::SeqCst) > SAVE_INTERVAL_MS
        {
            self.save_state();
        }
    }

    /// 上游 `saveState()`：调用方已经合并了保存频率（运行中最多每隔几秒一次）。
    fn save_state(&self) {
        let _guard = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.dirty.store(false, Ordering::SeqCst);
        self.last_save.store(now_millis(), Ordering::SeqCst);
        if let Err(error) = save_batch_state(&self.context, &self.config_dir) {
            eprintln!("[xdm] Error saving batch state {}: {error}", self.task.id);
        }
    }
}

/// 合并条目的轨道下载监听器：不给轨道挑名字、不改名，等两条轨道都完成后触发合并。
struct TrackListener {
    task: Arc<BatchDownloaderTask>,
    item: Arc<BatchFile>,
    left: Arc<AtomicI32>,
}

impl BatchFileListener for TrackListener {
    fn on_connected(&self, _file: &Arc<BatchFile>, response: &HttpResponseMeta) {
        self.item.set_server_modified(response.last_modified_millis);
        self.task.dirty.store(true, Ordering::SeqCst);
    }

    fn on_bytes(&self, file: &Arc<BatchFile>, count: i64) {
        self.task.on_bytes(file, count);
    }

    fn on_complete(&self, _file: &Arc<BatchFile>) -> Option<DownloadError> {
        None
    }

    fn on_done(&self, file: &Arc<BatchFile>) {
        self.task.dirty.store(true, Ordering::SeqCst);
        if self.task.stop_flag.load(Ordering::SeqCst) {
            return;
        }
        match file.status() {
            ChunkStatus::Failed => self.task.settle(
                &self.item,
                ChunkStatus::Failed,
                Some(file.error().unwrap_or(DownloadError::InternalError)),
            ),
            // 轨道没有内容就没有可合并的东西。
            ChunkStatus::Skipped => self.task.settle(
                &self.item,
                ChunkStatus::Failed,
                Some(DownloadError::InvalidResponse),
            ),
            ChunkStatus::Finished => {
                if self.left.fetch_sub(1, Ordering::SeqCst) == 1 {
                    merge_guarded(&self.task, &self.item);
                }
            }
            _ => {}
        }
    }
}

/// 删除合并条目在临时目录中的轨道（`<tempDir>/batch-<id>/` 整个目录）。
pub fn delete_batch_tracks(task: &BatchDownloadTaskInfo) {
    if let Some(folder) = task.track_folder() {
        let _ = fs::remove_dir_all(folder);
    }
}

fn is_part_file_name(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix('.')
        .and_then(|value| value.strip_suffix(".xdm-part"))
    else {
        return false;
    };
    !middle.is_empty() && middle.chars().all(|c| c.is_ascii_digit())
}

/// 删除批量目录中未完成的分片文件；若目录因此为空则一并删除。
pub fn delete_batch_part_files(batch_folder: &str) {
    let folder = Path::new(batch_folder);
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if is_part_file_name(name) {
            let path = entry.path();
            if path.is_file() {
                let _ = fs::remove_file(path);
            }
        }
    }
    let _ = fs::remove_dir(folder);
}

/// 删除批量任务在该目录中创建的全部内容（状态中记录已完成文件的文件名与分片文件），
/// 目录仅在别无他物时删除；绝不动批量任务之外的文件。
pub fn delete_batch_files(context: &BatchTaskContext) {
    let folder = Path::new(&context.batch_folder);
    for file in &context.files {
        if file.status() == ChunkStatus::Finished {
            if let Some(name) = file.final_name() {
                let _ = fs::remove_file(folder.join(name));
            }
        }
    }
    delete_batch_part_files(&context.batch_folder);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::batch_models::BatchItem;
    use crate::engines::xdm::host::{CommitResult, DownloadType, InitInfo};
    use crate::engines::xdm::muxer::{OutputKind, SegmentInfo};
    use crate::engines::xdm::response::HttpResponseReader;
    use crate::engines::xdm::retriever::XdmClientError;
    use std::collections::{BTreeMap, HashMap};
    use std::io::Cursor;
    use std::sync::atomic::AtomicU64;

    struct MapClient {
        replies: HashMap<String, Result<(i32, Vec<u8>, Option<(String, String)>), XdmClientError>>,
    }

    impl MapClient {
        fn new() -> Self {
            Self {
                replies: HashMap::new(),
            }
        }

        fn add(mut self, url: &str, status: i32, body: &[u8]) -> Self {
            self.replies
                .insert(url.to_string(), Ok((status, body.to_vec(), None)));
            self
        }

        fn add_disposition(
            mut self,
            url: &str,
            status: i32,
            body: &[u8],
            disposition: &str,
        ) -> Self {
            self.replies.insert(
                url.to_string(),
                Ok((
                    status,
                    body.to_vec(),
                    Some(("content-disposition".into(), disposition.into())),
                )),
            );
            self
        }

        fn add_tls(mut self, url: &str) -> Self {
            self.replies
                .insert(url.to_string(), Err(XdmClientError::Tls("bad cert".into())));
            self
        }
    }

    impl XdmHttpClient for MapClient {
        fn get_response(
            &self,
            url: &str,
            headers: Option<&HeaderMap>,
            cookie: Option<&str>,
            start: i64,
            end: Option<i64>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            self.get_response_range(url, headers, cookie, Some((start, end)))
        }

        fn get_response_range(
            &self,
            url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            _range: Option<(i64, Option<i64>)>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            let reply = match self.replies.get(url) {
                Some(Ok((status, body, extra))) => Ok((*status, body.clone(), extra.clone())),
                Some(Err(XdmClientError::Tls(message))) => {
                    Err(XdmClientError::Tls(message.clone()))
                }
                Some(Err(XdmClientError::Network(message))) => {
                    Err(XdmClientError::Network(message.clone()))
                }
                None => panic!("unexpected url {url}"),
            };
            match reply {
                Ok((status, body, extra)) => {
                    let mut headers = HashMap::new();
                    if let Some((name, value)) = extra {
                        headers.insert(name, value);
                    }
                    let content_length =
                        (status == 200 || status == 206).then_some(body.len() as i64);
                    Ok(HttpResponseReader::new(
                        HttpResponseMeta {
                            status_code: status,
                            content_length,
                            final_url: None,
                            content_disposition: headers.get("content-disposition").cloned(),
                            content_type: headers.get("content-type").cloned(),
                            last_modified_millis: None,
                            validator: None,
                            headers,
                        },
                        Box::new(Cursor::new(body)),
                    ))
                }
                Err(error) => Err(error),
            }
        }
    }

    struct RecordingHost {
        state: Mutex<HostState>,
        wake: Condvar,
    }

    #[derive(Default)]
    struct HostState {
        success: Option<FinalInfo>,
        failed: Option<DownloadError>,
        paused: bool,
        progress: Vec<ProgressInfo>,
        activated: bool,
        dir_ready: bool,
    }

    impl RecordingHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(HostState::default()),
                wake: Condvar::new(),
            })
        }

        fn wait_success(&self) -> FinalInfo {
            let mut state = self.state.lock().unwrap();
            let (guard, _) = self
                .wake
                .wait_timeout_while(state, Duration::from_secs(10), |state| {
                    state.success.is_none() && state.failed.is_none()
                })
                .unwrap();
            state = guard;
            assert!(
                state.failed.is_none(),
                "download failed: {:?}",
                state.failed
            );
            state.success.clone().expect("no success callback")
        }
    }

    impl DownloadHost for RecordingHost {
        fn app_dir(&self) -> &str {
            ""
        }
        fn apply_speed_limit(&self) -> bool {
            false
        }
        fn speed_limit(&self) -> i64 {
            0
        }
        fn on_download_activated(&self, _id: i64) {
            self.state.lock().unwrap().activated = true;
        }
        fn on_download_init(&self, _data: &InitInfo, _download_type: DownloadType) {}
        fn on_download_progress(&self, event: &ProgressInfo) {
            self.state.lock().unwrap().progress.push(event.clone());
        }
        fn on_download_success(&self, event: &FinalInfo) {
            self.state.lock().unwrap().success = Some(event.clone());
            self.wake.notify_all();
        }
        fn on_download_failed(&self, _id: i64, error: DownloadError) {
            self.state.lock().unwrap().failed = Some(error);
            self.wake.notify_all();
        }
        fn on_download_paused(&self, _id: i64, _event: PauseEvent) {
            self.state.lock().unwrap().paused = true;
        }
        fn prepare_for_writing(&self, folder: &Path) -> bool {
            if fs::create_dir_all(folder).is_err() {
                return false;
            }
            self.state.lock().unwrap().dir_ready = true;
            true
        }
        fn fills_gaps(&self, _folder: &Path) -> bool {
            false
        }
        fn commit_output_file(
            &self,
            _id: i64,
            _part: &Path,
            _download_type: DownloadType,
        ) -> CommitResult {
            CommitResult::Failed(DownloadError::OutputWriteError)
        }
    }

    struct ConcatMuxer;

    impl Muxer for ConcatMuxer {
        fn mux(
            &self,
            _segments: &[String],
            _output: &Path,
            _progress: &mut dyn FnMut(i32),
            _temp_dir: &str,
            _independent_segment: bool,
            _is_mp4: bool,
            _discontinuous: bool,
        ) -> bool {
            false
        }
        fn mux_two_files(
            &self,
            file1: &str,
            file2: &str,
            output: &Path,
            _progress: &mut dyn FnMut(i32),
            _temp_dir: &str,
        ) -> bool {
            match (fs::read(file1), fs::read(file2)) {
                (Ok(mut first), Ok(second)) => {
                    first.extend_from_slice(&second);
                    fs::write(output, first).is_ok()
                }
                _ => false,
            }
        }
        fn mux_streams(
            &self,
            _audio_segments: &[String],
            _video_segments: &[String],
            _output: &Path,
            _progress: &mut dyn FnMut(i32),
            _temp_dir: &str,
            _independent_segment: bool,
            _is_mp4: bool,
            _discontinuous: bool,
        ) -> bool {
            false
        }
        fn stop(&self) {}
        fn output_container(&self) -> Option<String> {
            Some("mkv".into())
        }
        fn output_kind(&self) -> OutputKind {
            OutputKind::Remuxed
        }
        fn set_segment_info(&self, _info: BTreeMap<String, SegmentInfo>) {}
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qwget-xdm-batch-task-{}-{}-{}",
            tag,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn item(url: &str, file_name: &str, audio_url: Option<&str>) -> BatchItem {
        BatchItem {
            url: url.into(),
            file_name: file_name.into(),
            cookie_group: -1,
            known_size: None,
            name_from_page: false,
            audio_url: audio_url.map(str::to_string),
        }
    }

    fn task_info(
        dir: &Path,
        items: Vec<BatchItem>,
        temp: Option<&Path>,
        max_piece: i32,
    ) -> BatchDownloadTaskInfo {
        BatchDownloadTaskInfo {
            id: 77,
            name: "batch".into(),
            folder: dir.to_string_lossy().into_owned(),
            headers: None,
            origin: None,
            max_piece,
            cookies: vec![],
            items,
            temp_dir: temp.map(|path| path.to_string_lossy().into_owned()),
        }
    }

    #[test]
    fn plain_batch_downloads_skips_no_content_and_completes() {
        let dir = temp_dir("plain");
        let info = task_info(
            &dir,
            vec![
                item("https://e.com/a", "a.bin", None),
                item("https://e.com/empty", "empty.bin", None),
            ],
            None,
            2,
        );
        let client = Arc::new(MapClient::new().add("https://e.com/a", 200, b"aaa").add(
            "https://e.com/empty",
            204,
            b"",
        ));
        let host = RecordingHost::new();
        let config_dir = dir.join("config").to_string_lossy().into_owned();
        let task = Arc::new(BatchDownloaderTask::new(
            info,
            client,
            host.clone(),
            config_dir,
            BatchTaskConfig::default(),
            None,
        ));
        task.start();
        let success = host.wait_success();
        assert_eq!(success.id, 77);
        assert_eq!(success.file_size, 3);
        assert_eq!(success.final_file_name, "batch");
        assert_eq!(success.final_output_folder, dir.to_string_lossy());
        assert_eq!(success.failed_files, 0);
        let batch_dir = dir.join("batch");
        assert_eq!(fs::read(batch_dir.join("a.bin")).unwrap(), b"aaa");
        assert!(!batch_dir.join("empty.bin").exists());
        assert_eq!(task.context().files[0].status(), ChunkStatus::Finished);
        assert_eq!(task.context().files[1].status(), ChunkStatus::Skipped);
        assert_eq!(fs::read_dir(&batch_dir).unwrap().flatten().count(), 1);
        let state = host.state.lock().unwrap();
        assert!(state.activated);
        assert!(state.dir_ready);
        assert!(!state.progress.is_empty());
        let last = state.progress.last().unwrap();
        // 上游 ProgressTracker 每 500 ms 才刷新一次百分比；极短任务可能保留上次数值。
        assert!(last.progress <= 100);
        assert_eq!(last.files_done, 2);
        assert_eq!(last.files_total, 2);
        assert_eq!(last.failed_files, 0);
        assert_eq!(last.slots[0].status, ChunkStatus::Finished);
        drop(state);
        assert!(dir.join("config").join("77.state").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_file_does_not_stop_other_items_and_reports_failed_count() {
        let dir = temp_dir("partial");
        let info = task_info(
            &dir,
            vec![
                item("https://e.com/ok", "ok.bin", None),
                item("https://e.com/bad", "bad.bin", None),
            ],
            None,
            2,
        );
        let client = Arc::new(
            MapClient::new()
                .add("https://e.com/ok", 200, b"ok")
                .add_tls("https://e.com/bad"),
        );
        let host = RecordingHost::new();
        let task = Arc::new(BatchDownloaderTask::new(
            info,
            client,
            host.clone(),
            dir.join("config").to_string_lossy().into_owned(),
            BatchTaskConfig::default(),
            None,
        ));
        task.start();
        let success = host.wait_success();
        assert_eq!(success.failed_files, 1);
        assert_eq!(success.file_size, 2);
        assert_eq!(task.context().files[0].status(), ChunkStatus::Finished);
        assert_eq!(task.context().files[1].status(), ChunkStatus::Failed);
        assert_eq!(
            task.context().files[1].error(),
            Some(DownloadError::TlsError)
        );
        assert_eq!(fs::read(dir.join("batch").join("ok.bin")).unwrap(), b"ok");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_name_is_sanitized_and_deduplicated_against_taken_names() {
        let dir = temp_dir("names");
        let info = task_info(
            &dir,
            vec![
                item("https://e.com/one", "taken.bin", None),
                item("https://e.com/two", "other.bin", None),
            ],
            None,
            1,
        );
        let client = Arc::new(
            MapClient::new()
                .add_disposition(
                    "https://e.com/one",
                    200,
                    b"one",
                    "attachment; filename=\"other.bin\"",
                )
                .add("https://e.com/two", 200, b"two"),
        );
        let host = RecordingHost::new();
        let task = Arc::new(BatchDownloaderTask::new(
            info,
            client,
            host.clone(),
            dir.join("config").to_string_lossy().into_owned(),
            BatchTaskConfig::default(),
            None,
        ));
        task.start();
        host.wait_success();
        assert_eq!(
            fs::read(dir.join("batch").join("other_1.bin")).unwrap(),
            b"one"
        );
        assert_eq!(
            fs::read(dir.join("batch").join("other.bin")).unwrap(),
            b"two"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merged_item_downloads_tracks_merges_and_rewrites_extension() {
        let dir = temp_dir("merged");
        let temp = dir.join("tmp");
        let info = task_info(
            &dir,
            vec![item(
                "https://e.com/v",
                "movie.mp4",
                Some("https://e.com/a"),
            )],
            Some(&temp),
            2,
        );
        let client = Arc::new(MapClient::new().add("https://e.com/v", 200, b"VID").add(
            "https://e.com/a",
            200,
            b"AUD",
        ));
        let host = RecordingHost::new();
        let factory: MuxerFactory = Arc::new(|| Arc::new(ConcatMuxer) as Arc<dyn Muxer>);
        let task = Arc::new(BatchDownloaderTask::new(
            info,
            client,
            host.clone(),
            dir.join("config").to_string_lossy().into_owned(),
            BatchTaskConfig::default(),
            Some(factory),
        ));
        task.start();
        let success = host.wait_success();
        assert_eq!(success.failed_files, 0);
        assert_eq!(success.file_size, 6);
        assert_eq!(task.context().files[0].status(), ChunkStatus::Finished);
        assert_eq!(
            task.context().files[0].final_name().as_deref(),
            Some("movie.mkv")
        );
        assert_eq!(
            fs::read(dir.join("batch").join("movie.mkv")).unwrap(),
            b"VIDAUD"
        );
        assert!(!dir.join("batch").join("movie.mp4").exists());
        // 轨道下载到 <tempDir>/batch-77/，合并后轨道文件与空目录都被清理。
        assert!(!temp.join("batch-77").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_helpers_remove_parts_and_tracks_but_keep_finished_files() {
        let dir = temp_dir("delete");
        let batch = dir.join("batch");
        fs::create_dir_all(&batch).unwrap();
        fs::write(batch.join("keep.bin"), b"k").unwrap();
        fs::write(batch.join(".0.xdm-part"), b"p").unwrap();
        fs::write(batch.join(".x1.xdm-part"), b"not-part").unwrap();
        let temp = dir.join("tmp");
        fs::create_dir_all(temp.join("batch-9")).unwrap();
        fs::write(temp.join("batch-9").join("1.video"), b"v").unwrap();
        let context = BatchTaskContext {
            id: 9,
            batch_folder: batch.to_string_lossy().into_owned(),
            files: vec![Arc::new(BatchFile::with_values(
                0,
                ChunkStatus::Finished,
                1,
                1,
                Some("keep.bin".into()),
                None,
            ))],
        };
        let info = BatchDownloadTaskInfo {
            id: 9,
            name: "batch".into(),
            folder: dir.to_string_lossy().into_owned(),
            headers: None,
            origin: None,
            max_piece: 0,
            cookies: vec![],
            items: vec![],
            temp_dir: Some(temp.to_string_lossy().into_owned()),
        };
        delete_batch_tracks(&info);
        assert!(!temp.join("batch-9").exists());
        delete_batch_files(&context);
        assert!(!batch.join("keep.bin").exists());
        assert!(!batch.join(".0.xdm-part").exists());
        assert!(batch.join(".x1.xdm-part").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
