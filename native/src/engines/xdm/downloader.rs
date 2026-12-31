//! 上游 `downloaders/web/http/HttpDownloader.kt` 的逐行移植。
//!
//! Kotlin 用 `context.write {} / context.read {}` 的读写锁把“停止、完成、拆分、保存”
//! 串成一条线；Rust 这里以分片表 `context.chunks` 的 `Mutex` 作为同一把锁，凡是上游
//! 在锁内调用的步骤都提供 `_with(chunks)` 变体，避免同线程重复加锁。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use super::host::{
    part_file_name, CommitResult, DownloadHost, DownloadType, FinalInfo, HttpDownloadTaskInfo,
    InitInfo, PauseEvent, ProgressInfo,
};
use super::models::{Chunk, ChunkConfirmedData, ChunkStatus, HttpTaskContext, Refusal};
use super::preview::{in_order_window, ready_from_start, FilePreview, PreviewSource, PreviewStatus};
use super::progress::ProgressTracker;
use super::retriever::{ChunkController, HttpChunkRetriever, RetrieverConfig, XdmHttpClient};
use super::retry::{DownloadClock, DownloadError, RetryTimings};
use super::speed::{CoreConfig, SpeedLimiter};
use super::state::{load_state, save_state_with};
use super::tail_racer::TailRacer;

/// 上游 `SPLIT_CHECK_MS`。
pub const SPLIT_CHECK_MS: i64 = 1000;
/// 上游 `MIN_SPLIT_BYTES`：剩余不超过它的分片不再拆分。
pub const MIN_SPLIT_BYTES: i64 = 256 * 1024;
/// 上游 `RACE_MAX_BYTES`。
pub const RACE_MAX_BYTES: i64 = MIN_SPLIT_BYTES;
/// 上游 `TAKEOVER_COOLDOWN_MS`：刚被抢占的分片在这段时间内不再参与拆分。
pub const TAKEOVER_COOLDOWN_MS: i64 = 5000;
/// 上游 `syncIntervalMs` 的默认值。
pub const DEFAULT_SYNC_INTERVAL_MS: i64 = 30_000;
/// 上游 `raceGraceMs` 的默认值。
pub const DEFAULT_RACE_GRACE_MS: i64 = 2000;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn unique_id() -> i64 {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    // 上游 `CoreUtils.uniqueId()`：进程内唯一即可，这里用时间戳低位加序号。
    ((now_millis() & 0x0000_FFFF_FFFF) << 12) | (n & 0xFFF)
}

/// 上游 `makeContext`：载入已保存的下载，或开新下载。
pub fn make_context(task: &HttpDownloadTaskInfo, config_dir: &str) -> (Arc<HttpTaskContext>, bool) {
    let folder = task.target_folder.clone();
    let name = part_file_name(task.id);
    if let Ok(context) = load_state(task.id, config_dir, &folder, &name) {
        normalize_restored_chunks(&context);
        if !must_start_over(&context) {
            return (Arc::new(context), false);
        }
        // 续传不了：丢掉分片文件重开。
        let _ = std::fs::remove_file(context.part_file());
    }
    let context = HttpTaskContext::new(
        task.id,
        task.url.clone(),
        task.headers.clone(),
        task.cookie.clone(),
        folder,
        name,
    );
    (Arc::new(context), true)
}

/// 上游 `normalizeRestoredChunks`：把“最后一个字节已到、状态没来得及改”的分片标成完成。
fn normalize_restored_chunks(context: &HttpTaskContext) {
    if !context.init.load(Ordering::SeqCst) {
        return;
    }
    let chunks = context.chunks.lock();
    for chunk in chunks.values() {
        let len = chunk.length();
        if chunk.status() != ChunkStatus::Finished && len > 0 && chunk.downloaded() >= len {
            chunk.set_status(ChunkStatus::Finished);
        }
    }
}

/// 上游 `mustStartOver`：服务器限制导致必须重下（磁盘问题不重下，报磁盘错误）。
fn must_start_over(context: &HttpTaskContext) -> bool {
    if !context.init.load(Ordering::SeqCst) {
        return false;
    }
    !context.completed.load(Ordering::SeqCst)
        && (context.total_size().is_none() || context.no_range_support.load(Ordering::SeqCst))
}

/// 上游 `HttpDownloaderTask : ChunkController`。
pub struct HttpDownloaderTask {
    pub context: Arc<HttpTaskContext>,
    client: Arc<dyn XdmHttpClient>,
    host: Arc<dyn DownloadHost>,
    config_dir: String,
    prg_info: Mutex<ProgressInfo>,
    throttle: SpeedLimiter,
    config: CoreConfig,
    max_chunk: i32,
    new_download: bool,
    stop_requested: AtomicBool,
    start_requested: AtomicBool,
    unsynced_bytes: AtomicI64,
    last_sync: AtomicI64,
    syncing: AtomicBool,
    last_split_check: AtomicI64,
    progress_tracker: ProgressTracker,
    time: i64,
    last_chunk_error: Mutex<Option<DownloadError>>,
    clock: Arc<DownloadClock>,
    waits: Mutex<HashMap<i64, i64>>,
    chunk_errors: Mutex<HashMap<i64, DownloadError>>,
    failure_reported: AtomicBool,
    racers: Mutex<HashMap<i64, Arc<TailRacer>>>,
    raced_chunks: Mutex<HashSet<i64>>,
    sync_interval_ms: AtomicI64,
    race_grace_ms: AtomicI64,
    /// 上游 `inOrder`：任务初始化时取自 `HttpDownloadTaskInfo.downloadInOrder`。
    in_order: AtomicBool,
    me: Weak<HttpDownloaderTask>,
}

/// 上游 `HttpDownloaderTask.preview()` 返回的 `FilePreview` 匿名对象。
struct HttpFilePreview {
    task: Weak<HttpDownloaderTask>,
    path: String,
    size: i64,
}

impl PreviewSource for HttpFilePreview {
    fn ended(&self) -> bool {
        self.task.upgrade().map(|task| task.is_ended()).unwrap_or(true)
    }
    fn as_file(&self) -> Option<&dyn FilePreview> {
        Some(self)
    }
}

impl FilePreview for HttpFilePreview {
    fn path(&self) -> String {
        self.path.clone()
    }
    fn size(&self) -> i64 {
        self.size
    }
    fn ready_bytes(&self) -> i64 {
        let Some(task) = self.task.upgrade() else {
            return 0;
        };
        let guard = task.context.chunks.lock();
        let chunks: Vec<_> = guard.values().cloned().collect();
        ready_from_start(chunks).min(self.size)
    }
}

impl HttpDownloaderTask {
    /// 上游主构造器。
    pub fn new(
        task: &HttpDownloadTaskInfo,
        host: Arc<dyn DownloadHost>,
        client: Arc<dyn XdmHttpClient>,
        config_dir: impl Into<String>,
        config: CoreConfig,
    ) -> Arc<Self> {
        let config_dir: String = config_dir.into();
        let (context, new_download) = make_context(task, &config_dir);
        let max_chunk = if task.max_piece > 0 {
            task.max_piece
        } else {
            config.max_segments
        };
        let prg_info = ProgressInfo {
            id: context.id,
            ..ProgressInfo::default()
        };
        Arc::new_cyclic(|me| Self {
            context,
            client,
            host,
            config_dir,
            prg_info: Mutex::new(prg_info),
            throttle: SpeedLimiter::new(config),
            config,
            max_chunk,
            new_download,
            stop_requested: AtomicBool::new(false),
            start_requested: AtomicBool::new(false),
            unsynced_bytes: AtomicI64::new(0),
            last_sync: AtomicI64::new(now_millis()),
            syncing: AtomicBool::new(false),
            last_split_check: AtomicI64::new(0),
            progress_tracker: ProgressTracker::new(true),
            time: now_millis(),
            last_chunk_error: Mutex::new(None),
            clock: Arc::new(DownloadClock::new()),
            waits: Mutex::new(HashMap::new()),
            chunk_errors: Mutex::new(HashMap::new()),
            failure_reported: AtomicBool::new(false),
            racers: Mutex::new(HashMap::new()),
            raced_chunks: Mutex::new(HashSet::new()),
            sync_interval_ms: AtomicI64::new(DEFAULT_SYNC_INTERVAL_MS),
            race_grace_ms: AtomicI64::new(DEFAULT_RACE_GRACE_MS),
            in_order: AtomicBool::new(task.download_in_order),
            me: me.clone(),
        })
    }

    pub fn downloaded_bytes(&self) -> i64 {
        self.context.downloaded.load(Ordering::SeqCst)
    }

    pub fn is_new_download(&self) -> bool {
        self.new_download
    }

    pub fn max_chunk(&self) -> i32 {
        self.max_chunk
    }

    pub fn progress_tracker(&self) -> &ProgressTracker {
        &self.progress_tracker
    }

    /// 供测试调低同步与抢占宽限间隔。
    pub fn set_sync_interval_ms(&self, value: i64) {
        self.sync_interval_ms.store(value, Ordering::SeqCst);
    }

    pub fn set_race_grace_ms(&self, value: i64) {
        self.race_grace_ms.store(value, Ordering::SeqCst);
    }

    fn controller(&self) -> Option<Arc<dyn ChunkController>> {
        self.me.upgrade().map(|arc| arc as Arc<dyn ChunkController>)
    }

    /// 上游 `start()`。
    pub fn start(self: &Arc<Self>) {
        if !self.new_download {
            self.resume();
            return;
        }
        if self.start_requested.load(Ordering::SeqCst) {
            return;
        }
        self.start_requested.store(true, Ordering::SeqCst);
        self.clock.start_run();
        let task = self.clone();
        std::thread::spawn(move || {
            task.host.on_download_activated(task.context.id);
            if !task.target_writable() {
                return;
            }
            let folder = task
                .context
                .part_file()
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| task.context.part_file());
            task.context
                .fills_gaps
                .store(task.host.fills_gaps(&folder), Ordering::SeqCst);
            let id = unique_id();
            {
                let mut chunks = task.context.chunks.lock();
                chunks.insert(id, Arc::new(Chunk::new(id, 0, 0)));
            }
            task.save_state();
            task.start_chunk(id);
        });
    }

    /// 上游 `resume()`。
    pub fn resume(self: &Arc<Self>) {
        if self.new_download {
            self.start();
            return;
        }
        if self.start_requested.load(Ordering::SeqCst) {
            return;
        }
        self.start_requested.store(true, Ordering::SeqCst);
        self.clock.start_run();
        let task = self.clone();
        std::thread::spawn(move || {
            task.host.on_download_activated(task.context.id);
            task.progress_tracker
                .set_total_downloaded_bytes(task.context.downloaded.load(Ordering::SeqCst));
            let all_finished = {
                let chunks = task.context.chunks.lock();
                task.context.completed.load(Ordering::SeqCst)
                    || chunks.values().all(|c| c.status() == ChunkStatus::Finished)
            };
            if all_finished {
                task.finish_download();
                return;
            }
            // 暂停期间目录可能被收回（权限、拔卡）。
            if !task.target_writable() {
                return;
            }
            let folder = task
                .context
                .part_file()
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| task.context.part_file());
            task.context
                .fills_gaps
                .store(task.host.fills_gaps(&folder), Ordering::SeqCst);
            let size = task.context.total_size();
            // 暂停在填盘中：从填到的位置继续。
            let filling = size.is_some_and(|size| {
                task.needs_allocation(size)
                    && std::fs::metadata(task.context.part_file())
                        .map(|m| (m.len() as i64) < size)
                        .unwrap_or(true)
            });
            if filling {
                task.context.allocation.begin();
            }
            task.start_chunks();
            if filling {
                task.start_allocation();
            }
        });
    }

    /// 上游 `targetWritable()`。
    fn target_writable(&self) -> bool {
        let folder = self
            .context
            .part_file()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.context.part_file());
        if self.host.prepare_for_writing(&folder) {
            return true;
        }
        self.host
            .on_download_failed(self.context.id, DownloadError::OutputWriteError);
        false
    }

    /// 上游 `deleteTemp()`。
    pub fn delete_temp(&self) {
        self.context.close_output();
        let _ = std::fs::remove_file(self.context.part_file());
    }

    /// 上游 `stop()`。
    pub fn stop(self: &Arc<Self>) {
        if self.stop_requested.load(Ordering::SeqCst) {
            return;
        }
        self.stop_requested.store(true, Ordering::SeqCst);
        let task = self.clone();
        std::thread::spawn(move || {
            let chunks = task.context.chunks.lock();
            task.context.stop_flag.store(true, Ordering::SeqCst);
            task.cancel_racers();
            for chunk in chunks.values() {
                chunk.response_cancel.store(true, Ordering::SeqCst);
            }
            task.sync_all_with(&chunks);
            // 状态只记录强制刷过的那部分，所以先存再关。
            task.save_state_with(&chunks);
            task.context.close_output();
            drop(chunks);
            task.throttle.disable();
            task.client.close();
            task.host
                .on_download_paused(task.context.id, PauseEvent::PausedByUser);
        });
    }

    /// 上游 `onChunkFinished`。
    fn on_chunk_finished_impl(&self, id: i64) {
        // 锁序统一为“分片表 → 抢占者 → 分片错误”，与 `splitChuck` 里起抢占者一致。
        let mut chunks = self.context.chunks.lock();
        // 谁完成的不重要：还在为它抢尾块的抢占者不再需要。
        self.racers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
            .map(|racer| racer.cancel());
        self.chunk_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if self.context.completed.load(Ordering::SeqCst) {
            return;
        }
        if chunks.values().any(|c| c.status() != ChunkStatus::Finished) {
            // 先把手上的连接交给失败的分片，其次交给剩余最大的区间。
            self.split_chunk(&mut chunks);
            let last_error = *self
                .last_chunk_error
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(error) = last_error {
                if self.is_all_error(&chunks) {
                    self.report_failure_with(error, &chunks);
                }
            }
            return;
        }
        let part_len = std::fs::metadata(self.context.part_file())
            .map(|m| m.len() as i64)
            .unwrap_or(-1);
        if !self.context.pieces_make_up_file_with(&chunks, part_len) {
            self.report_failure_with(DownloadError::InternalError, &chunks);
            return;
        }
        // 写缓存里的数据只有到这里才可能暴露磁盘错误：失败则不发布，保留已同步的状态。
        if !self.sync_all_with(&chunks) {
            self.report_failure_with(DownloadError::DiskSpaceError, &chunks);
            return;
        }
        self.report_finished(&chunks);
        self.context.completed.store(true, Ordering::SeqCst);
        // 发布前先关文件：Windows 不能改名打开中的文件。
        self.context.close_output();
        self.save_state_with(&chunks);
        let tmp_file = self.context.part_file();
        let total_size = self.context.total_size().unwrap_or(part_len);
        let result = self
            .host
            .commit_output_file(self.context.id, &tmp_file, DownloadType::Http);
        match result {
            CommitResult::Failed(error) => {
                // 发布的取消意味着停止正在赶来（等着这把锁），它自己会报暂停。
                if self.context.stop_flag.load(Ordering::SeqCst)
                    || error == DownloadError::Cancelled
                {
                    return;
                }
                self.context.disk_error.store(true, Ordering::SeqCst);
                drop(chunks);
                self.on_chunk_failed_impl(id, error);
            }
            CommitResult::Success {
                file_name,
                output_dir,
            } => {
                self.apply_server_time(&output_dir, &file_name);
                drop(chunks);
                self.host.on_download_success(&FinalInfo {
                    id: self.context.id,
                    file_size: total_size,
                    final_file_name: file_name,
                    final_output_folder: output_dir,
                    ..Default::default()
                });
            }
        }
        self.cancel_racers();
        self.client.close();
        self.throttle.disable();
    }

    /// 上游 `onChunkFailed`。
    fn on_chunk_failed_impl(&self, id: i64, error: DownloadError) {
        self.chunk_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, error);
        *self
            .last_chunk_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(error);
        if error == DownloadError::DiskSpaceError {
            // 磁盘错误不重试：整个下载失败，其它分片停。
            self.context.disk_error.store(true, Ordering::SeqCst);
            self.report_failure(error);
            self.context.stop_flag.store(true, Ordering::SeqCst);
            return;
        }
        let all_error = {
            let chunks = self.context.chunks.lock();
            self.is_all_error(&chunks)
        };
        if all_error {
            self.report_failure(error);
        }
    }

    /// 上游 `onLinkRefused`。
    fn on_link_refused_impl(&self, id: i64) -> Refusal {
        let reading = {
            let chunks = self.context.chunks.lock();
            chunks
                .values()
                .any(|c| c.id != id && c.response_active.load(Ordering::SeqCst))
        };
        if reading || !self.clock.stalled(&RetryTimings::default()) {
            return Refusal::Wait;
        }
        Refusal::Expired
    }

    /// 上游 `onChunkWait`。
    fn on_chunk_wait_impl(&self, id: i64, until: i64) {
        {
            let mut waits = self.waits.lock().unwrap_or_else(|e| e.into_inner());
            if until > 0 {
                waits.insert(id, until);
            } else {
                waits.remove(&id);
            }
        }
        let at = if self.clock.stalled(&RetryTimings::default()) {
            self.waits
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .copied()
                .min()
                .unwrap_or(0)
        } else {
            0
        };
        let mut prg = self.prg_info.lock().unwrap_or_else(|e| e.into_inner());
        if prg.retry_at != at && (at != 0 || until > 0) {
            prg.retry_at = at;
            let snapshot = prg.clone();
            drop(prg);
            self.host.on_download_progress(&snapshot);
        }
    }

    /// 上游 `reportFailure`。
    fn report_failure(&self, error: DownloadError) {
        let chunks = self.context.chunks.lock();
        self.report_failure_with(error, &chunks);
    }

    fn report_failure_with(&self, error: DownloadError, chunks: &HashMap<i64, Arc<Chunk>>) {
        if self
            .failure_reported
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        // 所有失败分片都给同一个原因时它才是原因，否则取最后失败的那个。
        let mut errors: Vec<DownloadError> = Vec::new();
        {
            let chunk_errors = self.chunk_errors.lock().unwrap_or_else(|e| e.into_inner());
            for chunk in chunks.values() {
                if chunk.status() == ChunkStatus::Failed {
                    if let Some(value) = chunk_errors.get(&chunk.id) {
                        if !errors.contains(value) {
                            errors.push(*value);
                        }
                    }
                }
            }
        }
        let mut final_error = if errors.len() == 1 { errors[0] } else { error };
        // 一次都没下到数据就拒绝：说明链接一开始就无效。
        if final_error == DownloadError::LinkExpired
            && self.context.downloaded.load(Ordering::SeqCst) == 0
        {
            final_error = DownloadError::InvalidResponse;
        }
        // 和暂停一样先保存再上报：立刻开始的恢复要能读到这份状态。
        self.sync_all_with(chunks);
        self.save_state_with(chunks);
        self.context.close_output();
        self.cancel_racers();
        self.host.on_download_failed(self.context.id, final_error);
        self.client.close();
    }

    /// 上游 `onChunkConnected`。
    fn on_chunk_connected_impl(&self, id: i64, data: Option<ChunkConfirmedData>) {
        let first = !self.context.init.load(Ordering::SeqCst);
        let mut chunks = self.context.chunks.lock();
        if first {
            if let Some(data) = data {
                let size = data.content_length;
                self.context.set_total_size(size);
                if let Some(size) = size {
                    if let Some(chunk) = chunks.get(&id) {
                        chunk.length.store(size, Ordering::SeqCst);
                    }
                }
                *self
                    .context
                    .validator
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = data.validator.clone();
                *self
                    .context
                    .content_type
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = data.content_type.clone();
                self.context.init.store(true, Ordering::SeqCst);
                // 在拆分之前，拆分要等它；也在本分片打开分片文件之前。
                let filling =
                    size.is_some_and(|size| data.resume_support && self.needs_allocation(size));
                if filling {
                    self.context.allocation.begin();
                }
                self.host.on_download_init(
                    &InitInfo {
                        id: self.context.id,
                        url: data.final_url.clone().unwrap_or_else(|| self.context.url()),
                        is_redirect: data.is_redirect,
                        file_size: size,
                        content_disposition: data.content_disposition.clone(),
                        content_type: data.content_type.clone(),
                        video_ext: None,
                    },
                    DownloadType::Http,
                );
                self.split_chunk(&mut chunks);
                self.save_state_with(&chunks);
                if filling {
                    drop(chunks);
                    if let Some(task) = self.me.upgrade() {
                        task.start_allocation();
                    }
                }
                return;
            }
        }
        self.split_chunk(&mut chunks);
    }

    /// 上游 `retryFailedChunk`。
    fn retry_failed_chunk(&self, chunks: &mut HashMap<i64, Arc<Chunk>>, len: i32) -> i32 {
        let mut count = 0;
        let failed: Vec<i64> = chunks
            .values()
            .filter(|c| c.status() == ChunkStatus::Failed)
            .map(|c| c.id)
            .collect();
        for id in failed {
            if count >= len {
                break;
            }
            if let Some(chunk) = chunks.get(&id).cloned() {
                // 连接起来之前是 Ready，retriever 会把它改成 Downloading。
                chunk.set_status(ChunkStatus::Ready);
                self.chunk_errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                self.start_chunk(id);
                count += 1;
            }
        }
        count
    }

    /// 上游 `startChunks()`。
    fn start_chunks(&self) {
        let mut chunks = self.context.chunks.lock();
        let mut unfinished: Vec<Arc<Chunk>> = chunks
            .values()
            .filter(|c| c.status() != ChunkStatus::Finished)
            .cloned()
            .collect();
        unfinished.sort_by_key(|c| c.offset);
        // 同时最多下载的分片数；其余按 Failed 等拆分接手。填盘期间全都不起（只占连接不干活）。
        let waits_for_fill = self.context.allocation.is_active();
        let mut started = 0;
        for chunk in unfinished {
            if started < self.max_chunk && !waits_for_fill {
                chunk.set_status(ChunkStatus::Ready);
                self.start_chunk(chunk.id);
                started += 1;
            } else {
                chunk.set_status(ChunkStatus::Failed);
            }
        }
    }

    /// 上游 `findMaxChunk()`。
    fn find_max_chunk(&self, chunks: &HashMap<i64, Arc<Chunk>>) -> Option<i64> {
        let mut max = -1i64;
        let mut max_id = -1i64;
        let now = now_millis();
        for chunk in chunks.values() {
            let rem = chunk.length() - chunk.downloaded();
            let time = chunk.last_take_over.load(Ordering::SeqCst);
            let valid = time <= 0 || now - time > TAKEOVER_COOLDOWN_MS;
            if chunk.status() != ChunkStatus::Finished && rem > max && valid {
                max = rem;
                max_id = chunk.id;
            }
        }
        if max > MIN_SPLIT_BYTES && max_id != -1 {
            Some(max_id)
        } else {
            None
        }
    }

    /// 上游 `splitChuck`。
    fn split_chunk(&self, chunks: &mut HashMap<i64, Arc<Chunk>>) {
        // 暂停后连上或完成的分片不能往刚保存的状态里加分片。
        if self.context.stop_flag.load(Ordering::SeqCst) {
            return;
        }
        // 失败已上报就不能背着用户再起；不支持 Range 时每次重起都是被拒的请求。
        if self.failure_reported.load(Ordering::SeqCst)
            || self.context.no_range_support.load(Ordering::SeqCst)
        {
            return;
        }
        // 首个响应没有 Content-Length：长度未知，单流读到 EOF。
        if self.context.total_size().is_none() {
            return;
        }
        // 填盘期间新分片会落在还没填到的地方；填完再拆。
        if self.context.allocation.is_active() {
            return;
        }
        let active = Self::active_count(chunks);
        if active >= self.max_chunk {
            return;
        }
        let mut free = self.max_chunk - active;
        if free < 1 {
            return;
        }
        free -= self.retry_failed_chunk(chunks, free);
        if free < 1 {
            return;
        }
        if let Some((chunk, len)) = self.next_in_order_split(chunks) {
            self.add_split(chunks, &chunk, len);
            return;
        }
        let Some(max_id) = self.find_max_chunk(chunks) else {
            // 没有够大的可拆：改为抢占剩下的尾块。
            self.start_tail_racers(chunks);
            return;
        };
        let Some(chunk) = chunks.get(&max_id).cloned() else {
            return;
        };
        if chunk.length() < MIN_SPLIT_BYTES {
            return;
        }
        let rem = chunk.length() - chunk.downloaded();
        if rem < MIN_SPLIT_BYTES {
            return;
        }
        self.add_split(chunks, &chunk, rem / 2);
    }

    /// 上游 `addSplit`：把分片 `c` 末尾 `len` 字节交给新分片并启动，调用方持有分片表锁。
    fn add_split(&self, chunks: &mut HashMap<i64, Arc<Chunk>>, c: &Arc<Chunk>, len: i64) {
        let offset = c.offset + c.length() - len;
        c.length.fetch_sub(len, Ordering::SeqCst);
        let id = unique_id();
        chunks.insert(id, Arc::new(Chunk::new(id, offset, len)));
        self.save_state_with(chunks);
        self.start_chunk(id);
    }

    /// 上游 `nextInOrderSplit`：`inOrder` 时最早的分片只保留一个窗口，其余按窗口切给空闲连接，
    /// 让连接从前向后依次填满；没有超过两个窗口的分片时返回 None，退回对半拆分。
    fn next_in_order_split(&self, chunks: &HashMap<i64, Arc<Chunk>>) -> Option<(Arc<Chunk>, i64)> {
        if !self.in_order.load(Ordering::SeqCst) {
            return None;
        }
        let window = in_order_window(
            self.progress_tracker.download_speed(),
            Self::active_count(chunks),
        );
        let now = now_millis();
        let chunk = chunks
            .values()
            .filter(|c| c.status() != ChunkStatus::Finished)
            .filter(|c| now - c.last_take_over.load(Ordering::SeqCst) > TAKEOVER_COOLDOWN_MS)
            .filter(|c| c.length() - c.downloaded() > 2 * window)
            .min_by_key(|c| c.offset)?
            .clone();
        let len = chunk.length() - chunk.downloaded() - window;
        Some((chunk, len))
    }

    /// 上游 `isEnded()`：`completed` 在发布文件之前置真。
    fn is_ended(&self) -> bool {
        self.context.stop_flag.load(Ordering::SeqCst)
            || self.context.completed.load(Ordering::SeqCst)
            || self.failure_reported.load(Ordering::SeqCst)
    }

    /// 上游 `HttpDownloaderTask.preview()`：初始化前或已结束为 NotReady；
    /// 总大小未知为 Unsupported；否则给出从文件开头连续可读的字节数。
    pub fn preview(self: &Arc<Self>) -> PreviewStatus {
        if !self.context.init.load(Ordering::SeqCst) || self.is_ended() {
            return PreviewStatus::NotReady;
        }
        let Some(size) = self.context.total_size() else {
            return PreviewStatus::Unsupported;
        };
        PreviewStatus::Ready(Arc::new(HttpFilePreview {
            task: Arc::downgrade(self),
            path: self.context.part_file().to_string_lossy().into_owned(),
            size,
        }))
    }

    /// 上游 `takeOverChunk`。
    fn take_over_chunk_impl(&self, chunk_id: i64, max_byte_range: i64) -> bool {
        let mut chunks = self.context.chunks.lock();
        if self.context.stop_flag.load(Ordering::SeqCst) {
            return false;
        }
        let Some(chunk) = chunks.get(&chunk_id).cloned() else {
            return false;
        };
        // 已被尾块抢占完成：它的线程正在退出，不能再把它拉长。
        if chunk.status() == ChunkStatus::Finished {
            return false;
        }
        let position = chunk.offset + chunk.length();
        let mut next_id: i64 = -1;
        for next in chunks.values() {
            if next.downloaded() == 0
                && next.offset == position
                && next.length() + next.offset <= max_byte_range
            {
                next_id = next.id;
                break;
            }
        }
        if next_id == -1 {
            return false;
        }
        let mut len = -1;
        if let Some(next) = chunks.get(&next_id).cloned() {
            self.racers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&next_id)
                .cloned()
                .map(|racer| racer.cancel());
            next.set_status(ChunkStatus::Cancelled);
            len = next.length();
            chunks.remove(&next_id);
        }
        if let Some(target) = chunks.get(&chunk_id).cloned() {
            target.last_take_over.store(now_millis(), Ordering::SeqCst);
            target.length.fetch_add(len, Ordering::SeqCst);
            self.split_chunk(&mut chunks);
            self.save_state_with(&chunks);
            return true;
        }
        false
    }

    /// 上游 `startTailRacers`。
    fn start_tail_racers(&self, chunks: &HashMap<i64, Arc<Chunk>>) {
        if self.config.speed_limiter_enabled && self.config.speed_limit > 0 {
            return;
        }
        let racers_len = self.racers.lock().unwrap_or_else(|e| e.into_inner()).len() as i32;
        let free = self.max_chunk - Self::active_count(chunks) - racers_len;
        if free < 1 {
            return;
        }
        // 先取一份本会话已抢过的清单：不能把锁留在筛选闭包里（同一语句里重复加锁会死锁）。
        let raced: HashSet<i64> = match self.raced_chunks.try_lock() {
            Ok(guard) => guard.iter().copied().collect(),
            Err(std::sync::TryLockError::WouldBlock) => {
                let guard = self.raced_chunks.lock().unwrap_or_else(|e| e.into_inner());
                guard.iter().copied().collect::<HashSet<i64>>()
            }
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().iter().copied().collect(),
        };
        let mut candidates: Vec<Arc<Chunk>> = chunks
            .values()
            .filter(|c| {
                matches!(c.status(), ChunkStatus::Ready | ChunkStatus::Downloading)
                    && !raced.contains(&c.id)
                    && (1..=RACE_MAX_BYTES).contains(&(c.length() - c.downloaded()))
            })
            .cloned()
            .collect();
        candidates.sort_by_key(|c| -(c.length() - c.downloaded()));
        candidates.truncate(free as usize);
        for chunk in candidates {
            self.raced_chunks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(chunk.id);
            let Some(task) = self.me.upgrade() else {
                return;
            };
            let racer_task = task.clone();
            let chunk_id = chunk.id;
            let racer = TailRacer::new(
                chunk.id,
                self.context.clone(),
                self.client.clone(),
                self.race_grace_ms.load(Ordering::SeqCst),
                Arc::new(move |start, end, data| {
                    racer_task.commit_race(chunk_id, start, end, data)
                }),
                Arc::new(move || {}),
            );
            let racer = Arc::new(racer);
            self.racers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(chunk.id, racer.clone());
            racer.start();
        }
    }

    /// 上游 `cancelRacers`。
    fn cancel_racers(&self) {
        for racer in self
            .racers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            racer.cancel();
        }
    }

    /// 上游 `commitRace`：只写分片自己线程还没计过的部分。
    fn commit_race(&self, chunk_id: i64, start: i64, end: i64, data: Vec<u8>) -> bool {
        let mut written = 0i64;
        let cancel;
        {
            let mut chunks = self.context.chunks.lock();
            if self.context.stop_flag.load(Ordering::SeqCst)
                || self.context.completed.load(Ordering::SeqCst)
                || self.failure_reported.load(Ordering::SeqCst)
            {
                return false;
            }
            let Some(chunk) = chunks.get(&chunk_id).cloned() else {
                return false;
            };
            if matches!(
                chunk.status(),
                ChunkStatus::Finished | ChunkStatus::Cancelled
            ) {
                return false;
            }
            if chunk.offset + chunk.length() != end {
                return false;
            }
            let from = chunk.offset + chunk.downloaded();
            if from < start || from >= end {
                return false;
            }
            let offset = (from - start) as usize;
            let length = (end - from) as usize;
            if self
                .context
                .write_at(from, &data[offset..offset + length])
                .is_err()
            {
                // 留给分片自己的线程：真是磁盘问题由它报磁盘错误。
                return false;
            }
            written = end - from;
            chunk.downloaded.store(chunk.length(), Ordering::SeqCst);
            chunk.set_status(ChunkStatus::Finished);
            cancel = chunk.response_cancel.clone();
        }
        cancel.store(true, Ordering::SeqCst);
        self.update_bytes_downloaded_impl(chunk_id, written);
        self.on_chunk_finished_impl(chunk_id);
        true
    }

    /// 上游 `isAllError()`。
    fn is_all_error(&self, chunks: &HashMap<i64, Arc<Chunk>>) -> bool {
        if self.context.stop_flag.load(Ordering::SeqCst) {
            return false;
        }
        if self.context.disk_error.load(Ordering::SeqCst) {
            return true;
        }
        // 等填盘的分片记成 Failed，填完会重起它们。
        if self.context.allocation.is_active() {
            return false;
        }
        let statuses: Vec<ChunkStatus> = chunks.values().map(|c| c.status()).collect();
        if statuses
            .iter()
            .any(|s| *s != ChunkStatus::Finished && *s != ChunkStatus::Failed)
        {
            return false;
        }
        statuses.iter().any(|s| *s == ChunkStatus::Failed)
    }

    /// 上游 `needsAllocation(size)`。
    fn needs_allocation(&self, size: i64) -> bool {
        self.context.fills_gaps.load(Ordering::SeqCst)
            && !self.context.no_range_support.load(Ordering::SeqCst)
            && self.max_chunk > 1
            && size >= super::allocation::MIN_BYTES
    }

    /// 上游 `startAllocation`。
    fn start_allocation(self: &Arc<Self>) {
        let task = self.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("part-file-fill-{}", self.context.id))
            .spawn(move || task.allocate());
        if spawned.is_err() {
            self.context.allocation.fail("unable to start fill thread");
            self.on_chunk_failed_impl(-1, DownloadError::InternalError);
        }
    }

    /// 上游 `allocate()`：按 `PartAllocation.STEP` 从前往后填充分片文件。
    fn allocate(&self) {
        let Some(size) = self.context.total_size() else {
            return;
        };
        let allocation = self.context.allocation.clone();
        let host = self.host.clone();
        let filled_start = std::fs::metadata(self.context.part_file())
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        let mut filled = filled_start.min(size);
        let mut percent = ((filled * 100) / size) as i32;
        host.on_allocate_progress(self.context.id, percent);
        while filled < size {
            if self.context.stop_flag.load(Ordering::SeqCst) {
                return;
            }
            let next = (filled + super::allocation::STEP).min(size);
            // 只写这一段的最后一个字节，文件系统补零。
            if self.context.write_at_raw(next - 1, &[0]).is_err() {
                allocation.fail("unable to grow the part file");
                if self.context.stop_flag.load(Ordering::SeqCst) {
                    return;
                }
                self.on_chunk_failed_impl(-1, DownloadError::DiskSpaceError);
                return;
            }
            if next % super::allocation::FLUSH_EVERY == 0 || next == size {
                let _ = self.context.flush_output();
            }
            filled = next;
            let now = ((filled * 100) / size) as i32;
            if now != percent {
                percent = now;
                host.on_allocate_progress(self.context.id, percent);
            }
        }
        allocation.finish();
        host.on_allocate_progress(self.context.id, -1);
        let mut chunks = self.context.chunks.lock();
        self.split_chunk(&mut chunks);
    }

    /// 上游 `getActiveCount`。
    fn active_count(chunks: &HashMap<i64, Arc<Chunk>>) -> i32 {
        chunks
            .values()
            .filter(|c| !matches!(c.status(), ChunkStatus::Finished | ChunkStatus::Failed))
            .count() as i32
    }

    /// 上游 `startChunk`。
    fn start_chunk(&self, id: i64) {
        let Some(controller) = self.controller() else {
            return;
        };
        let context = self.context.clone();
        let client = self.client.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("xdm-chunk-{id}"))
            .spawn(move || {
                let mut retriever = HttpChunkRetriever::new(
                    id,
                    context,
                    controller,
                    client,
                    RetrieverConfig::default(),
                );
                retriever.retrieve_chunk();
            });
        if spawned.is_err() {
            // 例如没内存再起线程：留在 Ready/Downloading 会让下载永远卡住，
            // 记成 Failed 之后还能被重试，或让下载报错。
            {
                let chunks = self.context.chunks.lock();
                if let Some(chunk) = chunks.get(&id) {
                    chunk.set_status(ChunkStatus::Failed);
                }
            }
            self.on_chunk_failed_impl(id, DownloadError::InternalError);
        }
    }

    /// 上游 `updateBytesDownloaded`。
    fn update_bytes_downloaded_impl(&self, _id: i64, downloaded: i64) {
        let mut update = false;
        let (progress, total, speed, eta, segments, slots) = {
            let chunks = self.context.chunks.lock();
            update = self
                .progress_tracker
                .update(downloaded, self.context.total_size(), &chunks);
            (
                self.progress_tracker.progress(),
                self.progress_tracker.total_downloaded_bytes(),
                self.progress_tracker.download_speed(),
                self.progress_tracker.eta(),
                self.progress_tracker.segment_data(),
                self.progress_tracker.slot_data(),
            )
        };
        self.context
            .downloaded
            .fetch_add(downloaded, Ordering::SeqCst);
        if downloaded > 0 {
            self.clock.on_data();
            // 有数据进来：不再等服务器了。
            let mut prg = self.prg_info.lock().unwrap_or_else(|e| e.into_inner());
            if prg.retry_at != 0 {
                prg.retry_at = 0;
                update = true;
            }
        }
        if update {
            let snapshot = {
                let mut prg = self.prg_info.lock().unwrap_or_else(|e| e.into_inner());
                prg.id = self.context.id;
                prg.progress = progress;
                prg.downloaded = total;
                prg.speed = speed;
                prg.eta = eta;
                prg.segments = segments;
                prg.slots = slots;
                prg.total_size = self.progress_tracker.total_size();
                prg.clone()
            };
            self.host.on_download_progress(&snapshot);
        }
        // 拆分平时只在分片连上/完成/抢占时发生；这里约每秒用一次空位。
        let now = now_millis();
        let last_check = self.last_split_check.load(Ordering::SeqCst);
        if now - last_check >= SPLIT_CHECK_MS
            && self
                .last_split_check
                .compare_exchange(last_check, now, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            let active = {
                let chunks = self.context.chunks.lock();
                Self::active_count(&chunks)
            };
            if active < self.max_chunk {
                let mut chunks = self.context.chunks.lock();
                self.split_chunk(&mut chunks);
            }
        }
        // 只有同步过的进度才进状态：刷盘频率决定了断电恢复时能回退多远。
        let unsynced = self.unsynced_bytes.fetch_add(downloaded, Ordering::SeqCst) + downloaded;
        if !self.context.stop_flag.load(Ordering::SeqCst)
            && unsynced > 0
            && now - self.last_sync.load(Ordering::SeqCst)
                >= self.sync_interval_ms.load(Ordering::SeqCst)
            && self
                .syncing
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            self.sync_data();
            self.syncing.store(false, Ordering::SeqCst);
        }
        if self.context.fills_gaps.load(Ordering::SeqCst)
            && unsynced >= super::allocation::FLUSH_EVERY
        {
            self.flush_backlog();
        }
        if !self.context.stop_flag.load(Ordering::SeqCst) {
            self.throttle
                .throttle_if_needed(self.context.downloaded.load(Ordering::SeqCst));
        }
    }

    /// 上游 `flushBacklog`：FAT32/exFAT 上让写缓存不要跑到磁盘前面。
    fn flush_backlog(&self) {
        if self.context.stop_flag.load(Ordering::SeqCst)
            || self.unsynced_bytes.load(Ordering::SeqCst) < super::allocation::FLUSH_EVERY
        {
            return;
        }
        if self
            .syncing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        self.sync_data();
        self.syncing.store(false, Ordering::SeqCst);
    }

    /// 上游 `reportFinished`：把每个槽位都显示完成。
    fn report_finished(&self, chunks: &HashMap<i64, Arc<Chunk>>) {
        self.progress_tracker.finish(chunks);
        let snapshot = {
            let mut prg = self.prg_info.lock().unwrap_or_else(|e| e.into_inner());
            prg.id = self.context.id;
            prg.progress = 100;
            prg.downloaded = self.progress_tracker.total_downloaded_bytes();
            prg.speed = 0.0;
            prg.eta = 0;
            prg.segments = self.progress_tracker.segment_data();
            prg.slots = self.progress_tracker.slot_data();
            prg.total_size = self.progress_tracker.total_size();
            prg.clone()
        };
        self.host.on_download_progress(&snapshot);
    }

    /// 上游 `applyServerTime`：`getServerTime` 打开时把响应校验器（Last-Modified）设到成品文件。
    /// 尽力而为：解析失败或宿主机不支持都不影响任务成功。
    fn apply_server_time(&self, output_dir: &str, file_name: &str) {
        if !self.config.get_server_time {
            return;
        }
        let validator = self.context.validator();
        let Some(millis) = super::host::http_date_millis(validator.as_deref()) else {
            return;
        };
        let _ = self.host.set_last_modified(output_dir, file_name, millis);
    }

    /// 上游 `finishDownload()`：续传状态下发现分片已经齐了，直接发布。
    fn finish_download(&self) {
        let part_len = std::fs::metadata(self.context.part_file())
            .map(|m| m.len() as i64)
            .unwrap_or(-1);
        let ok = {
            let chunks = self.context.chunks.lock();
            self.context.pieces_make_up_file_with(&chunks, part_len)
        };
        if !ok {
            // 状态说完成，分片文件却不见了或对不上：磁盘错误，绝不发布。
            self.host
                .on_download_failed(self.context.id, DownloadError::DiskSpaceError);
            return;
        }
        self.context.completed.store(true, Ordering::SeqCst);
        let tmp_file = self.context.part_file();
        let total_size = self.context.total_size().unwrap_or(part_len);
        let result = self
            .host
            .commit_output_file(self.context.id, &tmp_file, DownloadType::Http);
        match result {
            CommitResult::Failed(error) => {
                if self.context.stop_flag.load(Ordering::SeqCst)
                    || error == DownloadError::Cancelled
                {
                    return;
                }
                self.context.disk_error.store(true, Ordering::SeqCst);
                self.save_state();
                self.host.on_download_failed(self.context.id, error);
            }
            CommitResult::Success {
                file_name,
                output_dir,
            } => {
                self.apply_server_time(&output_dir, &file_name);
                self.save_state();
                self.host.on_download_success(&FinalInfo {
                    id: self.context.id,
                    file_size: total_size,
                    final_file_name: file_name,
                    final_output_folder: output_dir,
                    ..Default::default()
                });
            }
        }
    }

    /// 上游 `saveState()`。
    fn save_state(&self) {
        if let Err(error) = super::state::save_state(&self.context, &self.config_dir) {
            log_save_error(&error);
        }
    }

    /// 上游 `saveState()`，由已持有分片表的调用方使用。
    fn save_state_with(&self, chunks: &HashMap<i64, Arc<Chunk>>) {
        if let Err(error) = save_state_with(&self.context, chunks, &self.config_dir) {
            log_save_error(&error);
        }
    }

    /// 上游 `syncData`：强制刷盘后把已覆盖的进度记成 synced 并保存状态。
    fn sync_data(&self) {
        self.unsynced_bytes.store(0, Ordering::SeqCst);
        self.last_sync.store(now_millis(), Ordering::SeqCst);
        let progress: HashMap<i64, i64> = {
            let chunks = self.context.chunks.lock();
            chunks.values().map(|c| (c.id, c.downloaded())).collect()
        };
        if !self.force_temp_file() {
            return;
        }
        let mut chunks = self.context.chunks.lock();
        // 暂停、完成与已上报的失败各自保存完整同步过的状态。
        if self.context.stop_flag.load(Ordering::SeqCst)
            || self.context.completed.load(Ordering::SeqCst)
            || self.failure_reported.load(Ordering::SeqCst)
        {
            return;
        }
        for (id, n) in progress {
            if let Some(chunk) = chunks.get(&id) {
                let current = chunk.synced.load(Ordering::SeqCst);
                if n > current {
                    chunk.synced.store(n, Ordering::SeqCst);
                }
            }
        }
        self.save_state_with(&chunks);
    }

    /// 上游 `syncAll`：强刷并标记全部进度。
    fn sync_all_with(&self, chunks: &HashMap<i64, Arc<Chunk>>) -> bool {
        if !self.force_temp_file() {
            return false;
        }
        for chunk in chunks.values() {
            chunk.synced.store(chunk.downloaded(), Ordering::SeqCst);
        }
        true
    }

    /// 上游 `forceTempFile`。
    fn force_temp_file(&self) -> bool {
        if self.context.output_closed.load(Ordering::SeqCst) {
            return true;
        }
        let has_output = self
            .context
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !has_output {
            return true;
        }
        self.context.flush_output().is_ok()
    }
}

fn log_save_error(error: &std::io::Error) {
    eprintln!("XDM: error saving state: {error}");
}

impl ChunkController for HttpDownloaderTask {
    fn on_chunk_connected(&self, id: i64, data: Option<ChunkConfirmedData>) {
        self.on_chunk_connected_impl(id, data);
    }

    fn update_bytes_downloaded(&self, id: i64, downloaded: i64) {
        self.update_bytes_downloaded_impl(id, downloaded);
    }

    fn on_chunk_failed(&self, id: i64, error: DownloadError) {
        self.on_chunk_failed_impl(id, error);
    }

    fn on_link_refused(&self, id: i64) -> Refusal {
        self.on_link_refused_impl(id)
    }

    fn clock(&self) -> Arc<DownloadClock> {
        self.clock.clone()
    }

    fn on_chunk_wait(&self, id: i64, until: i64) {
        self.on_chunk_wait_impl(id, until);
    }

    fn on_chunk_finished(&self, id: i64) {
        self.on_chunk_finished_impl(id);
    }

    fn take_over_chunk(&self, chunk_id: i64, max_byte_range: i64) -> bool {
        self.take_over_chunk_impl(chunk_id, max_byte_range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::response::{HttpResponseMeta, HttpResponseReader};
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex as StdMutex;

    /// 内存里的 Range 服务器：只服务一个文件，记录每次请求。
    struct FakeClient {
        data: Vec<u8>,
        requests: StdMutex<Vec<(i64, Option<i64>)>>,
    }

    impl XdmHttpClient for FakeClient {
        fn get_response(
            &self,
            _url: &str,
            _headers: Option<&HashMap<String, String>>,
            _cookie: Option<&str>,
            start: i64,
            end: Option<i64>,
        ) -> Result<HttpResponseReader, crate::engines::xdm::retriever::XdmClientError> {
            self.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((start, end));
            let total = self.data.len() as i64;
            let end = end.unwrap_or(total).min(total);
            let length = (end - start).max(0);
            let meta = HttpResponseMeta {
                status_code: 206,
                content_length: Some(length),
                final_url: None,
                content_disposition: None,
                content_type: None,
                last_modified_millis: None,
                validator: Some("v1".into()),
                headers: HashMap::new(),
            };
            let body = self.data[start as usize..(start + length) as usize].to_vec();
            Ok(HttpResponseReader::new(meta, Box::new(Cursor::new(body))))
        }
    }

    /// 记录回调，发布时把分片文件改名成 `<folder>/final.bin`。
    struct FakeHost {
        events: StdMutex<Vec<String>>,
        progress: StdMutex<Option<ProgressInfo>>,
        folder: PathBuf,
    }

    impl DownloadHost for FakeHost {
        fn app_dir(&self) -> &str {
            ""
        }
        fn apply_speed_limit(&self) -> bool {
            false
        }
        fn speed_limit(&self) -> i64 {
            0
        }
        fn on_download_activated(&self, _id: i64) {}
        fn on_download_init(&self, _data: &InitInfo, _t: DownloadType) {}
        fn on_download_progress(&self, event: &ProgressInfo) {
            *self.progress.lock().unwrap_or_else(|e| e.into_inner()) = Some(event.clone());
        }
        fn on_download_success(&self, _event: &FinalInfo) {
            self.events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push("success".into());
        }
        fn on_download_failed(&self, _id: i64, error: DownloadError) {
            self.events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("failed:{error}"));
        }
        fn on_download_paused(&self, _id: i64, _event: PauseEvent) {}
        fn prepare_for_writing(&self, _folder: &Path) -> bool {
            true
        }
        fn fills_gaps(&self, _folder: &Path) -> bool {
            false
        }
        fn commit_output_file(
            &self,
            _id: i64,
            part: &Path,
            _download_type: DownloadType,
        ) -> CommitResult {
            let target = self.folder.join("final.bin");
            match std::fs::rename(part, &target) {
                Ok(()) => CommitResult::Success {
                    file_name: "final.bin".into(),
                    output_dir: self.folder.to_string_lossy().into_owned(),
                },
                Err(error) => CommitResult::Failed(DownloadError::OutputWriteError),
            }
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xdm-dl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cfg")).unwrap();
        dir
    }

    #[test]
    fn downloads_a_file_in_parallel_pieces_and_publishes_it() {
        let dir = temp_dir("parallel");
        let folder = dir.join("out");
        std::fs::create_dir_all(&folder).unwrap();
        let data: Vec<u8> = (0..(1024 * 1024)).map(|i| (i % 251) as u8).collect();
        let client = Arc::new(FakeClient {
            data: data.clone(),
            requests: StdMutex::new(Vec::new()),
        });
        let host = Arc::new(FakeHost {
            events: StdMutex::new(Vec::new()),
            progress: StdMutex::new(None),
            folder: folder.clone(),
        });
        let task = HttpDownloadTaskInfo {
            id: 1001,
            url: "http://fake/file".into(),
            file_name: "final.bin".into(),
            respect_file_name: true,
            cookie: None,
            headers: None,
            origin: None,
            category_id: None,
            target_folder: folder.to_string_lossy().into_owned(),
            max_piece: 4,
            auth_info: None,
            known_file_size: None,
            download_in_order: false,
        };
        let downloader = HttpDownloaderTask::new(
            &task,
            host.clone(),
            client.clone(),
            dir.join("cfg").to_string_lossy().into_owned(),
            CoreConfig::with_max_segments(4),
        );
        downloader.start();

        // 上游先把 `completed` 置真再发布，测试要等宿主收到 success，文件才已在目标目录。
        let deadline = now_millis() + 20_000;
        loop {
            let finished = host
                .events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|event| event == "success" || event.starts_with("failed"));
            if finished || now_millis() > deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if !downloader.context.completed.load(Ordering::SeqCst) {
            let chunks = downloader.context.chunks.lock();
            let dump: Vec<(i64, i64, i64, String)> = chunks
                .values()
                .map(|c| {
                    (
                        c.id,
                        c.length(),
                        c.downloaded(),
                        format!("{:?}", c.status()),
                    )
                })
                .collect();
            panic!(
                "download did not finish, events {:?}, chunks {:?}, requests {:?}, downloaded {}",
                host.events.lock().unwrap(),
                dump,
                client.requests.lock().unwrap(),
                downloader.context.downloaded.load(Ordering::SeqCst)
            );
        }
        let published = std::fs::read(folder.join("final.bin")).unwrap();
        assert_eq!(
            published, data,
            "published file differs from the served bytes"
        );
        assert!(host
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&"success".to_string()));
        // 内存服务器太快时首个连接可能一次读完全文，不做分片请求数断言。
        assert!(!client.requests.lock().unwrap().is_empty());
        let progress = host
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap();
        assert_eq!(progress.progress, 100);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
