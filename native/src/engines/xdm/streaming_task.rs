//! 逐行移植自 XDM `downloaders/web/streaming/downloader/StreamingDownloaderTask.kt`：
//! HLS/DASH 流式任务基类——并发分段下载与重试回调、进度/限速、暂停等待、
//! 后处理解密、单流/双流合并、字幕落盘、播放列表文件夹与旁挂文件保底发布。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::dash::SubtitleTrack;
use super::dash_task::{dash_file_ext, init_dash_download};
use super::hls::HlsKeyStore;
use super::hls_task::{file_ext_from_url, init_hls_download, post_process_chunks, HlsInitError};
use super::host::{
    AssemblyNote, CommitResult, DownloadHost, DownloadType, FinalInfo, InitInfo, PauseEvent,
    ProgressInfo,
};
use super::models::ChunkStatus;
use super::muxer::{Muxer, OutputKind, SegmentInfo};
use super::playlist_folder::{PlaylistFolder, PlaylistSegment, ENTRY as PLAYLIST_ENTRY};
use super::preview::{PreviewSource, PreviewStatus};
use super::progress::ProgressTracker;
use super::retriever::XdmHttpClient;
use super::retry::{DownloadClock, DownloadError, RetryTimings};
use super::segment_probe::{extension_of, foreign, locate};
use super::speed::{CoreConfig, SpeedLimiter};
use super::streaming_preview::{interleave_by_time, StreamingPreview};
use super::state::{save_dash_state, save_hls_state};
use super::streaming::{
    DashTaskContext, HlsTaskContext, StreamingChunk, StreamingChunkRetriever, SUBS_TAG,
};
use super::subtitle::{subtitle_file_name, to_srt};
use super::subtitles::srt_bytes;

const STOP_WAIT_MS: u64 = 30_000;

/// 上游 `download()` 的 `finally { over = true }`：任何返回路径都标记下载已结束。
struct OverOnDrop<'a>(&'a AtomicBool);

impl Drop for OverOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// 流式任务的上下文枚举（HLS / DASH），保持两边独立字段类型但共用调度层。
pub enum StreamingTaskContext {
    Hls(HlsTaskContext),
    Dash(DashTaskContext),
}

impl StreamingTaskContext {
    fn id(&self) -> i64 {
        match self {
            Self::Hls(ctx) => ctx.id,
            Self::Dash(ctx) => ctx.id,
        }
    }

    fn temp_folder(&self) -> &str {
        match self {
            Self::Hls(ctx) => &ctx.temp_folder,
            Self::Dash(ctx) => &ctx.temp_folder,
        }
    }

    fn temp_file_name(&self) -> &str {
        match self {
            Self::Hls(ctx) => &ctx.temp_file_name,
            Self::Dash(ctx) => &ctx.temp_file_name,
        }
    }

    fn chunks(&self) -> &Vec<Arc<StreamingChunk>> {
        match self {
            Self::Hls(ctx) => &ctx.chunks,
            Self::Dash(ctx) => &ctx.chunks,
        }
    }

    fn init(&self) -> bool {
        match self {
            Self::Hls(ctx) => ctx.init.load(Ordering::SeqCst),
            Self::Dash(ctx) => ctx.init.load(Ordering::SeqCst),
        }
    }

    fn set_init(&self, value: bool) {
        match self {
            Self::Hls(ctx) => ctx.init.store(value, Ordering::SeqCst),
            Self::Dash(ctx) => ctx.init.store(value, Ordering::SeqCst),
        }
    }

    fn total_size(&self) -> Option<i64> {
        match self {
            Self::Hls(ctx) => ctx.total_size(),
            Self::Dash(ctx) => ctx.total_size(),
        }
    }

    fn downloaded(&self) -> i64 {
        match self {
            Self::Hls(ctx) => ctx.downloaded.load(Ordering::SeqCst),
            Self::Dash(ctx) => ctx.downloaded.load(Ordering::SeqCst),
        }
    }

    fn add_downloaded(&self, bytes: i64) -> i64 {
        match self {
            Self::Hls(ctx) => ctx.downloaded.fetch_add(bytes, Ordering::SeqCst) + bytes,
            Self::Dash(ctx) => ctx.downloaded.fetch_add(bytes, Ordering::SeqCst) + bytes,
        }
    }

    fn headers(&self) -> Option<super::models::HeaderMap> {
        match self {
            Self::Hls(ctx) => ctx.headers.clone(),
            Self::Dash(ctx) => ctx.headers.clone(),
        }
    }

    fn cookie(&self) -> Option<String> {
        match self {
            Self::Hls(ctx) => ctx.cookie.clone(),
            Self::Dash(ctx) => ctx.cookie.clone(),
        }
    }

    fn stop_flag(&self) -> Arc<AtomicBool> {
        match self {
            Self::Hls(ctx) => Arc::clone(&ctx.stop_flag),
            Self::Dash(ctx) => Arc::clone(&ctx.stop_flag),
        }
    }

    fn completed(&self) -> bool {
        match self {
            Self::Hls(ctx) => ctx.completed.load(Ordering::SeqCst),
            Self::Dash(ctx) => ctx.completed.load(Ordering::SeqCst),
        }
    }

    fn set_completed(&self, value: bool) {
        match self {
            Self::Hls(ctx) => ctx.completed.store(value, Ordering::SeqCst),
            Self::Dash(ctx) => ctx.completed.store(value, Ordering::SeqCst),
        }
    }

    fn disk_error(&self) -> bool {
        match self {
            Self::Hls(ctx) => ctx.disk_error.load(Ordering::SeqCst),
            Self::Dash(ctx) => ctx.disk_error.load(Ordering::SeqCst),
        }
    }

    fn set_disk_error(&self, value: bool) {
        match self {
            Self::Hls(ctx) => ctx.disk_error.store(value, Ordering::SeqCst),
            Self::Dash(ctx) => ctx.disk_error.store(value, Ordering::SeqCst),
        }
    }

    fn has_separate_streams(&self) -> bool {
        match self {
            Self::Hls(ctx) => ctx.has_separate_streams.load(Ordering::SeqCst),
            Self::Dash(ctx) => ctx.has_separate_streams.load(Ordering::SeqCst),
        }
    }

    fn piece_completed_count(&self) -> i32 {
        match self {
            Self::Hls(ctx) => ctx.piece_completed_count.load(Ordering::SeqCst),
            Self::Dash(ctx) => ctx.piece_completed_count.load(Ordering::SeqCst),
        }
    }

    fn add_piece_completed(&self) {
        match self {
            Self::Hls(ctx) => {
                ctx.piece_completed_count.fetch_add(1, Ordering::SeqCst);
            }
            Self::Dash(ctx) => {
                ctx.piece_completed_count.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    fn set_assembling(&self, value: bool) {
        match self {
            Self::Hls(ctx) => ctx.assembling.store(value, Ordering::SeqCst),
            Self::Dash(ctx) => ctx.assembling.store(value, Ordering::SeqCst),
        }
    }

    fn set_mux_output_path(&self, path: Option<String>) {
        match self {
            Self::Hls(ctx) => ctx.set_mux_output_path(path),
            Self::Dash(ctx) => ctx.set_mux_output_path(path),
        }
    }

    fn muxed_container(&self) -> Option<String> {
        match self {
            Self::Hls(ctx) => ctx.muxed_container(),
            Self::Dash(ctx) => ctx.muxed_container(),
        }
    }

    fn set_muxed_container(&self, container: Option<String>) {
        match self {
            Self::Hls(ctx) => ctx.set_muxed_container(container),
            Self::Dash(ctx) => ctx.set_muxed_container(container),
        }
    }

    fn download_type(&self) -> DownloadType {
        match self {
            Self::Hls(_) => DownloadType::Hls,
            Self::Dash(_) => DownloadType::Dash,
        }
    }

    fn file_ext(&self) -> String {
        match self {
            Self::Hls(_) => ".mp4".to_string(),
            Self::Dash(ctx) => dash_file_ext(ctx),
        }
    }

    fn is_independent_segment(&self) -> bool {
        match self {
            Self::Hls(ctx) => ctx.independent.load(Ordering::SeqCst),
            Self::Dash(_) => false,
        }
    }

    fn has_discontinuity(&self) -> bool {
        match self {
            Self::Hls(ctx) => ctx.discontinuous.load(Ordering::SeqCst),
            Self::Dash(_) => false,
        }
    }

    fn save(&self, config_dir: &str) -> std::io::Result<()> {
        match self {
            Self::Hls(ctx) => save_hls_state(ctx, config_dir),
            Self::Dash(ctx) => save_dash_state(ctx, config_dir),
        }
    }
}

struct CompletionLatch {
    count: Mutex<usize>,
    ready: Condvar,
}

impl CompletionLatch {
    fn new(count: usize) -> Self {
        Self {
            count: Mutex::new(count),
            ready: Condvar::new(),
        }
    }

    fn count_down(&self) {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.ready.notify_all();
        }
    }

    /// 上游 `awaitUnlessStopped(latch)`：最多等 200ms 醒来检查停止标志。
    fn wait_unless_stopped(&self, stop: &AtomicBool) -> bool {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if *count == 0 {
                return true;
            }
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            let (guard, _) = self
                .ready
                .wait_timeout(count, Duration::from_millis(200))
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
        }
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

pub(crate) fn is_out_of_space(error: Option<&str>) -> bool {
    let Some(error) = error else {
        return false;
    };
    let lower = error.to_ascii_lowercase();
    [
        "enospc",
        "no space left on device",
        "not enough space on the disk",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn chunk_temp_path_in(temp_folder: &str, chunk: &StreamingChunk) -> String {
    let ext = file_ext_from_url(&chunk.url);
    let suffix = if chunk.is_encrypted() { ".enc" } else { "" };
    PathBuf::from(temp_folder)
        .join(format!("temp-{}.tmp.{}{}", chunk.id, ext, suffix))
        .to_string_lossy()
        .into_owned()
}

fn file_size(path: &Path) -> i64 {
    fs::metadata(path)
        .map(|meta| meta.len() as i64)
        .unwrap_or(0)
}

/// 流式下载任务基类（对应上游 `StreamingDownloaderTask`）。
pub struct StreamingDownloaderTask {
    context: Mutex<StreamingTaskContext>,
    config_dir: String,
    client: Arc<dyn XdmHttpClient>,
    muxer: Arc<dyn Muxer>,
    host: Arc<dyn DownloadHost>,
    core: CoreConfig,
    max_retries: u32,
    timings: RetryTimings,
    max_piece: i32,
    subtitle: Option<SubtitleTrack>,
    subtitle_playlist_url: Option<String>,
    keep_original_format: bool,
    progress_tracker: ProgressTracker,
    prg_info: Mutex<ProgressInfo>,
    last_update: AtomicI64,
    throttle: SpeedLimiter,
    stop_requested: AtomicBool,
    start_requested: AtomicBool,
    last_assemble_progress: AtomicI32,
    assemble_error: Mutex<Option<String>>,
    tls_failure: AtomicBool,
    busy_failure: AtomicBool,
    clock: Arc<DownloadClock>,
    waits: Mutex<BTreeMap<i64, i64>>,
    last_failure: Mutex<Option<DownloadError>>,
    key_cache: Mutex<BTreeMap<String, Vec<u8>>>,
    note: Mutex<Option<AssemblyNote>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    save_lock: Mutex<()>,
    /// 上游 `StreamingDownloaderTask.over`。
    over: AtomicBool,
    /// 上游 `preview by lazy`：运行中只创建一次，以记住尚未读取的入口播放列表。
    preview: Mutex<Option<Arc<StreamingPreview>>>,
}

impl StreamingDownloaderTask {
    /// 构造 HLS 任务（上游 `HlsDownloaderTask` 构造与基类字段）。
    #[allow(clippy::too_many_arguments)]
    pub fn new_hls(
        context: HlsTaskContext,
        config_dir: impl Into<String>,
        client: Arc<dyn XdmHttpClient>,
        muxer: Box<dyn Muxer>,
        host: Arc<dyn DownloadHost>,
        core: CoreConfig,
        max_retries: u32,
        timings: RetryTimings,
        max_piece: i32,
        subtitle: Option<SubtitleTrack>,
        keep_original_format: bool,
        subtitle_playlist_url: Option<String>,
    ) -> Arc<Self> {
        Self::new(
            StreamingTaskContext::Hls(context),
            config_dir.into(),
            client,
            muxer,
            host,
            core,
            max_retries,
            timings,
            max_piece,
            subtitle,
            keep_original_format,
            subtitle_playlist_url,
        )
    }

    /// 构造 DASH 任务（上游 `DashDownloaderTask` 构造与基类字段）。
    #[allow(clippy::too_many_arguments)]
    pub fn new_dash(
        context: DashTaskContext,
        config_dir: impl Into<String>,
        client: Arc<dyn XdmHttpClient>,
        muxer: Box<dyn Muxer>,
        host: Arc<dyn DownloadHost>,
        core: CoreConfig,
        max_retries: u32,
        timings: RetryTimings,
        max_piece: i32,
        subtitle: Option<SubtitleTrack>,
    ) -> Arc<Self> {
        Self::new(
            StreamingTaskContext::Dash(context),
            config_dir.into(),
            client,
            muxer,
            host,
            core,
            max_retries,
            timings,
            max_piece,
            subtitle,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        context: StreamingTaskContext,
        config_dir: String,
        client: Arc<dyn XdmHttpClient>,
        muxer: Box<dyn Muxer>,
        host: Arc<dyn DownloadHost>,
        core: CoreConfig,
        max_retries: u32,
        timings: RetryTimings,
        max_piece: i32,
        subtitle: Option<SubtitleTrack>,
        keep_original_format: bool,
        subtitle_playlist_url: Option<String>,
    ) -> Arc<Self> {
        let id = context.id();
        Arc::new(Self {
            context: Mutex::new(context),
            config_dir,
            client,
            muxer: Arc::from(muxer),
            host,
            core: core.clone(),
            max_retries,
            timings,
            max_piece,
            subtitle,
            subtitle_playlist_url,
            keep_original_format,
            progress_tracker: ProgressTracker::new(false),
            prg_info: Mutex::new(ProgressInfo {
                id,
                ..ProgressInfo::default()
            }),
            last_update: AtomicI64::new(0),
            throttle: SpeedLimiter::new(core),
            stop_requested: AtomicBool::new(false),
            start_requested: AtomicBool::new(false),
            last_assemble_progress: AtomicI32::new(-1),
            assemble_error: Mutex::new(None),
            tls_failure: AtomicBool::new(false),
            busy_failure: AtomicBool::new(false),
            clock: Arc::new(DownloadClock::new()),
            waits: Mutex::new(BTreeMap::new()),
            last_failure: Mutex::new(None),
            key_cache: Mutex::new(BTreeMap::new()),
            note: Mutex::new(None),
            worker: Mutex::new(None),
            save_lock: Mutex::new(()),
            over: AtomicBool::new(false),
            preview: Mutex::new(None),
        })
    }

    fn id(&self) -> i64 {
        self.prg_info.lock().unwrap_or_else(|e| e.into_inner()).id
    }

    fn stop_flag(&self) -> Arc<AtomicBool> {
        self.context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_flag()
    }

    fn stopped(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst) || self.stop_flag().load(Ordering::SeqCst)
    }

    fn setup_error(&self, fallback: DownloadError) -> DownloadError {
        if self.tls_failure.load(Ordering::SeqCst) {
            DownloadError::TlsError
        } else if self.busy_failure.load(Ordering::SeqCst) {
            DownloadError::ServerBusy
        } else {
            fallback
        }
    }

    /// 上游 `start()`：启动工作线程；`segmentsGone()` 时不动任何状态直接失败。
    pub fn start(self: &Arc<Self>) {
        if self.start_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        let handle = thread::Builder::new()
            .name(format!("xdm-stream-{}", self.id()))
            .spawn(move || {
                if let Some(problem) = me.segments_gone() {
                    me.client.close();
                    me.host.on_download_failed(me.id(), problem);
                    return;
                }
                let temp_folder = me
                    .context
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .temp_folder()
                    .to_string();
                let _ = fs::create_dir_all(temp_folder);
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| me.download())).is_err()
                {
                    me.client.close();
                    me.host
                        .on_download_failed(me.id(), me.setup_error(DownloadError::InternalError));
                }
            })
            .ok();
        *self.worker.lock().unwrap_or_else(|e| e.into_inner()) = handle;
    }

    /// 上游 `resume()`。
    pub fn resume(self: &Arc<Self>) {
        self.start();
    }

    /// 上游 `stop()`：后台线程置停止标志、关客户端/分句柄、等工作线程退出后保存状态并报暂停。
    pub fn stop(self: &Arc<Self>) {
        if self.stop_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        let _ = thread::Builder::new()
            .name(format!("xdm-stream-stop-{}", self.id()))
            .spawn(move || {
                me.context
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .stop_flag()
                    .store(true, Ordering::SeqCst);
                me.muxer.stop();
                me.client.close();
                {
                    let context = me.context.lock().unwrap_or_else(|e| e.into_inner());
                    for chunk in context.chunks() {
                        *chunk.file_handle.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    }
                }
                me.await_worker();
                me.save_context();
                me.throttle.disable();
                me.host
                    .on_download_paused(me.id(), PauseEvent::PausedByUser);
            });
    }

    fn await_worker(&self) {
        let handle = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(handle) = handle else {
            return;
        };
        let deadline = now_millis() + STOP_WAIT_MS as i64;
        while !handle.is_finished() && now_millis() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if handle.is_finished() {
            let _ = handle.join();
        }
        // 超过 30 秒仍未退出：与上游一致记录后放弃等待，线程分离。
    }

    /// 上游 `deleteTemp()`：清理临时目录和输出文件。
    pub fn delete_temp(&self) {
        self.cleanup();
        let output = self.output_file();
        if output.exists() {
            let _ = fs::remove_file(output);
        }
        if let StreamingTaskContext::Hls(ctx) =
            &*self.context.lock().unwrap_or_else(|e| e.into_inner())
        {
            super::hls::HlsKeyStore::delete(ctx.id, &self.config_dir);
        }
    }

    fn save_context(&self) {
        let _guard = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
        let _ = context.save(&self.config_dir);
    }

    fn output_file(&self) -> PathBuf {
        let (id, download_type, file_ext, temp_folder, temp_file_name) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            (
                context.id(),
                context.download_type(),
                context.file_ext(),
                context.temp_folder().to_string(),
                context.temp_file_name().to_string(),
            )
        };
        let path = self
            .host
            .output_file(id, download_type, &file_ext)
            .unwrap_or_else(|| {
                PathBuf::from(&temp_folder).join(format!("{temp_file_name}{file_ext}"))
            });
        self.context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_mux_output_path(Some(path.to_string_lossy().into_owned()));
        path
    }

    /// 上游 `segmentsGone()`。
    fn segments_gone(&self) -> Option<DownloadError> {
        let (init, completed, finished, temp_folder) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            let finished: Vec<Arc<StreamingChunk>> = context
                .chunks()
                .iter()
                .filter(|chunk| chunk.status() == ChunkStatus::Finished)
                .cloned()
                .collect();
            (
                context.init(),
                context.completed(),
                finished,
                context.temp_folder().to_string(),
            )
        };
        if !init || finished.is_empty() {
            return None;
        }
        let output = self.output_file();
        if completed && output.exists() {
            return None;
        }
        if PlaylistFolder::new(&temp_folder).is_built() {
            return None;
        }
        if finished
            .iter()
            .any(|chunk| !Path::new(&self.chunk_temp_file_name(chunk)).is_file())
        {
            Some(DownloadError::DiskSpaceError)
        } else {
            None
        }
    }

    /// 上游 `getChunkTempFileName(chunk)`。
    fn chunk_temp_file_name(&self, chunk: &StreamingChunk) -> String {
        let temp_folder = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .temp_folder()
            .to_string();
        chunk_temp_path_in(&temp_folder, chunk)
    }

    /// 上游 `previewEnded()`。
    fn preview_ended(&self) -> bool {
        if self.over.load(Ordering::SeqCst) {
            return true;
        }
        let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
        context.stop_flag().load(Ordering::SeqCst)
            || match &*context {
                StreamingTaskContext::Hls(ctx) => ctx.assembling.load(Ordering::SeqCst),
                StreamingTaskContext::Dash(ctx) => ctx.assembling.load(Ordering::SeqCst),
            }
    }

    /// 上游 `previewKeys()`：HLS 在内存缓存为空时从磁盘密钥库补齐；DASH 没有密钥。
    fn preview_keys(&self) -> BTreeMap<String, Vec<u8>> {
        let hls = match &*self.context.lock().unwrap_or_else(|e| e.into_inner()) {
            StreamingTaskContext::Hls(ctx) => Some(ctx.id),
            StreamingTaskContext::Dash(_) => None,
        };
        let Some(id) = hls else {
            return BTreeMap::new();
        };
        let mut cache = self.key_cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.is_empty() {
            cache.extend(HlsKeyStore::load(id, &self.config_dir));
        }
        cache.clone()
    }

    /// 上游 `StreamingDownloaderTask.preview()` / `DashDownloaderTask.preview()`：
    /// 初始化前或已结束为 NotReady；无法分段的清单为 Unsupported；否则给出持续增长的播放列表。
    pub fn preview(self: &Arc<Self>) -> PreviewStatus {
        // 上游 DashDownloaderTask 先于 super.preview() 检查 WebM/MKV MIME：即使未初始化或已停止也报 Unsupported。
        {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            if let StreamingTaskContext::Dash(dash) = &*context {
                let mimes = format!(
                    "{} {}",
                    dash.video_mime.to_ascii_lowercase(),
                    dash.audio_mime.to_ascii_lowercase()
                );
                if mimes.contains("webm") || mimes.contains("matroska") {
                    return PreviewStatus::Unsupported;
                }
            }
        }
        if self.preview_ended() {
            return PreviewStatus::NotReady;
        }
        let (chunks, temp_folder) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            if !context.init() {
                return PreviewStatus::NotReady;
            }
            (context.chunks().clone(), context.temp_folder().to_string())
        };
        let mut slot = self.preview.lock().unwrap_or_else(|e| e.into_inner());
        let source = match slot.as_ref() {
            Some(source) => source.clone(),
            None => {
                let keys_weak = Arc::downgrade(self);
                let ended_weak = Arc::downgrade(self);
                let created = Arc::new(StreamingPreview::new(
                    chunks,
                    move |chunk| PathBuf::from(chunk_temp_path_in(&temp_folder, chunk)),
                    move || {
                        keys_weak
                            .upgrade()
                            .map(|task| task.preview_keys())
                            .unwrap_or_default()
                    },
                    move || {
                        ended_weak
                            .upgrade()
                            .map(|task| task.preview_ended())
                            .unwrap_or(true)
                    },
                ));
                *slot = Some(created.clone());
                created
            }
        };
        drop(slot);
        if !source.supported() {
            return PreviewStatus::Unsupported;
        }
        PreviewStatus::Ready(source as Arc<dyn PreviewSource>)
    }

    fn download(self: &Arc<Self>) {
        let _over_guard = OverOnDrop(&self.over);
        let id = self.id();
        self.clock.start_run();
        self.host.on_download_activated(id);
        if !self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .init()
        {
            if !self.init_download() {
                if self.stopped() {
                    return;
                }
                let error = self.setup_error(DownloadError::InvalidResponse);
                self.host.on_download_failed(id, error);
                self.client.close();
                return;
            }
        }
        let output = self.output_file();
        let folder = output.parent().unwrap_or_else(|| Path::new("."));
        if !self.host.prepare_for_writing(folder) {
            self.host
                .on_download_failed(id, DownloadError::OutputWriteError);
            self.client.close();
            return;
        }
        self.download_chunks();
        // 与上游 finally 一致：无论成功失败都释放分段线程与 HTTP 客户端。
        self.client.close();
    }

    /// 上游 `initDownload()`：HLS 抓清单/密钥并建分段，DASH 直接返回初始化信息。
    fn init_download(&self) -> bool {
        let id = self.id();
        let mut context = self.context.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *context {
            StreamingTaskContext::Hls(hls) => {
                let stop = Arc::clone(&hls.stop_flag);
                let subtitle_url = self.subtitle_playlist_url.clone();
                match init_hls_download(
                    hls,
                    self.client.as_ref(),
                    &self.config_dir,
                    self.max_retries,
                    self.timings,
                    &stop,
                    subtitle_url.as_deref(),
                ) {
                    Ok(outcome) => {
                        *self.key_cache.lock().unwrap_or_else(|e| e.into_inner()) =
                            outcome.key_cache;
                        hls.init.store(true, Ordering::SeqCst);
                        let init_info = InitInfo {
                            id: outcome.info.id,
                            url: outcome.info.url,
                            is_redirect: outcome.info.is_redirect,
                            file_size: outcome.info.file_size,
                            content_disposition: outcome.info.content_disposition,
                            content_type: outcome.info.content_type,
                            video_ext: Some(outcome.info.video_ext),
                        };
                        drop(context);
                        self.save_context();
                        self.host.on_download_init(&init_info, DownloadType::Hls);
                        true
                    }
                    Err(error) => {
                        let mapped = match error {
                            HlsInitError::Stopped => return false,
                            HlsInitError::TlsError => {
                                self.tls_failure.store(true, Ordering::SeqCst);
                                DownloadError::TlsError
                            }
                            HlsInitError::ServerBusy => {
                                self.busy_failure.store(true, Ordering::SeqCst);
                                DownloadError::ServerBusy
                            }
                            HlsInitError::InvalidResponse => DownloadError::InvalidResponse,
                        };
                        drop(context);
                        if self.stopped() {
                            return false;
                        }
                        self.host.on_download_failed(id, mapped);
                        false
                    }
                }
            }
            StreamingTaskContext::Dash(dash) => {
                let info = init_dash_download(dash);
                dash.init.store(true, Ordering::SeqCst);
                let init_info = InitInfo {
                    id: info.id,
                    url: info.url,
                    is_redirect: info.is_redirect,
                    file_size: info.file_size,
                    content_disposition: info.content_disposition,
                    content_type: info.content_type,
                    video_ext: Some(info.video_ext),
                };
                drop(context);
                self.save_context();
                self.host.on_download_init(&init_info, DownloadType::Dash);
                true
            }
        }
    }

    fn download_chunks(self: &Arc<Self>) {
        if self.stopped() {
            return;
        }
        let (chunks, headers, cookie, temp_folder, stop, context_id) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            (
                context.chunks().clone(),
                context.headers(),
                context.cookie(),
                context.temp_folder().to_string(),
                context.stop_flag(),
                context.id(),
            )
        };
        let unfinished: Vec<Arc<StreamingChunk>> = chunks
            .into_iter()
            .filter(|chunk| chunk.status() != ChunkStatus::Finished)
            .collect();
        // 上游 preview 提交同时把未完成分段按播放时间交错，边下边看时音视频同步增长。
        let unfinished = interleave_by_time(unfinished);
        let latch = Arc::new(CompletionLatch::new(unfinished.len()));
        let queue = Arc::new(Mutex::new(unfinished));
        let concurrency = if self.max_piece > 0 {
            self.max_piece
        } else {
            self.core.max_segments
        }
        .max(1) as usize;
        // 上游 fixedThreadPool：每个线程循环领取一个未完成分段直到队列空。
        for _ in 0..concurrency {
            if self.stopped() {
                break;
            }
            let me = Arc::clone(self);
            let queue = Arc::clone(&queue);
            let latch_for_thread = Arc::clone(&latch);
            let client = Arc::clone(&self.client);
            let stop_flag = Arc::clone(&stop);
            let headers = headers.clone();
            let cookie = cookie.clone();
            let temp_folder = temp_folder.clone();
            let spawn = thread::Builder::new()
                .name(format!("xdm-seg-{context_id}"))
                .spawn(move || loop {
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    let piece = queue.lock().unwrap_or_else(|e| e.into_inner()).pop();
                    let Some(piece) = piece else {
                        break;
                    };
                    let progress_me = Arc::clone(&me);
                    let wait_me = Arc::clone(&me);
                    let file_me = Arc::clone(&me);
                    let completion_me = Arc::clone(&me);
                    let completion_latch = Arc::clone(&latch_for_thread);
                    let retriever = StreamingChunkRetriever::new(
                        piece,
                        Arc::clone(&client),
                        Arc::clone(&stop_flag),
                        headers.clone(),
                        cookie.clone(),
                        temp_folder.clone(),
                    )
                    .max_retries(me.max_retries)
                    .timings(me.timings)
                    .clock(Arc::clone(&me.clock))
                    .progress_callback(move |chunk, downloaded| {
                        progress_me.on_chunk_progress(chunk, downloaded)
                    })
                    .file_name_callback(move |chunk| file_me.chunk_temp_file_name(chunk))
                    .wait_callback(move |chunk, until| wait_me.on_chunk_wait(chunk, until))
                    .completion_callback(move |chunk| {
                        completion_latch.count_down();
                        completion_me.on_chunk_complete(chunk);
                    });
                    retriever.run();
                });
            if spawn.is_err() {
                latch.count_down();
            }
        }
        if !latch.wait_unless_stopped(&stop) {
            return;
        }
        self.save_context();
        if self.stopped() {
            return;
        }
        let (unfinished, any_progress) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            let unfinished: Vec<Arc<StreamingChunk>> = context
                .chunks()
                .iter()
                .filter(|chunk| chunk.tag != SUBS_TAG && chunk.status() != ChunkStatus::Finished)
                .cloned()
                .collect();
            let any_progress = context.chunks().iter().any(|chunk| {
                chunk.status() == ChunkStatus::Finished
                    || chunk.downloaded.load(Ordering::SeqCst) > 0
            });
            (unfinished, any_progress)
        };
        if !unfinished.is_empty() {
            let mut errors: Vec<DownloadError> = Vec::new();
            for chunk in &unfinished {
                if let Some(error) = chunk.error() {
                    if !errors.contains(&error) {
                        errors.push(error);
                    }
                }
            }
            let mut error = if errors.len() == 1 {
                errors[0]
            } else if let Some(last) = *self.last_failure.lock().unwrap_or_else(|e| e.into_inner())
            {
                last
            } else {
                errors
                    .first()
                    .copied()
                    .unwrap_or(DownloadError::InternalError)
            };
            if error == DownloadError::LinkExpired && !any_progress {
                error = DownloadError::InvalidResponse;
            }
            self.host.on_download_failed(self.id(), error);
            return;
        }
        self.assemble();
    }

    fn on_chunk_progress(&self, chunk: &StreamingChunk, downloaded: i64) {
        let _ = chunk;
        let (chunks, total_size, completed, id) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            (
                context.chunks().clone(),
                context.total_size(),
                context.piece_completed_count(),
                context.id(),
            )
        };
        let update = self
            .progress_tracker
            .update_streaming(downloaded, total_size, &chunks, completed);
        let progress = {
            let mut info = self.prg_info.lock().unwrap_or_else(|e| e.into_inner());
            info.progress = self.progress_tracker.progress();
            info.downloaded = self.progress_tracker.stream_downloaded_bytes();
            info.eta = self.progress_tracker.eta();
            info.speed = self.progress_tracker.download_speed();
            info.segments = self.progress_tracker.segment_data();
            info.slots = self.progress_tracker.slot_data();
            info.total_size = self.progress_tracker.total_size();
            let _ = id;
            info.clone()
        };
        let cumulative = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_downloaded(downloaded);
        let reset_retry = {
            let mut info = self.prg_info.lock().unwrap_or_else(|e| e.into_inner());
            if info.retry_at != 0 {
                info.retry_at = 0;
                true
            } else {
                false
            }
        };
        if reset_retry {
            let info = self
                .prg_info
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.host.on_download_progress(&info);
        }
        if update {
            let info = self
                .prg_info
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.host.on_download_progress(&info);
        }
        let now = now_millis();
        if now - self.last_update.load(Ordering::SeqCst) > 5000 {
            self.save_context();
            self.last_update.store(now, Ordering::SeqCst);
        }
        self.throttle.throttle_if_needed(cumulative);
        let _ = progress;
    }

    fn on_chunk_complete(&self, chunk: &StreamingChunk) {
        if self.stopped() {
            return;
        }
        let status = chunk.status();
        if status == ChunkStatus::Finished {
            self.context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .add_piece_completed();
        } else if status == ChunkStatus::Failed {
            *self.last_failure.lock().unwrap_or_else(|e| e.into_inner()) = chunk.error();
        }
        self.save_context();
    }

    fn on_chunk_wait(&self, chunk: &StreamingChunk, until: i64) {
        {
            let mut waits = self.waits.lock().unwrap_or_else(|e| e.into_inner());
            if until > 0 {
                waits.insert(chunk.id, until);
            } else {
                waits.remove(&chunk.id);
            }
        }
        if self.stopped() {
            return;
        }
        let at = if self.clock.stalled(&self.timings) {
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
        let mut emit = None;
        {
            let mut info = self.prg_info.lock().unwrap_or_else(|e| e.into_inner());
            if at != info.retry_at && (at != 0 || until > 0) {
                info.retry_at = at;
                emit = Some(info.clone());
            }
        }
        if let Some(info) = emit {
            self.host.on_download_progress(&info);
        }
    }

    /// 上游 `reportFinished()`：合并前一次性上报最终分段完成状态。
    fn report_finished(&self) {
        let chunks = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chunks()
            .clone();
        self.progress_tracker.finish_streaming(&chunks);
        let info = {
            let mut info = self.prg_info.lock().unwrap_or_else(|e| e.into_inner());
            info.progress = 100;
            info.downloaded = chunks
                .iter()
                .map(|chunk| chunk.downloaded.load(Ordering::SeqCst))
                .sum();
            if info.total_size.is_none() {
                let lengths: i64 = chunks
                    .iter()
                    .map(|chunk| chunk.length.load(Ordering::SeqCst))
                    .sum();
                if lengths > 0 {
                    info.total_size = Some(lengths);
                }
            }
            info.speed = 0.0;
            info.eta = 0;
            info.segments = self.progress_tracker.segment_data();
            info.slots = self.progress_tracker.slot_data();
            info.clone()
        };
        self.host.on_download_progress(&info);
    }

    fn post_process(&self) -> Result<(), String> {
        let mut context = self.context.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *context {
            StreamingTaskContext::Hls(hls) => {
                let mut cache = self.key_cache.lock().unwrap_or_else(|e| e.into_inner());
                let stop = Arc::clone(&hls.stop_flag);
                let config_dir = self.config_dir.clone();
                let mut save = |ctx: &HlsTaskContext| {
                    let _ = save_hls_state(ctx, &config_dir);
                };
                post_process_chunks(hls, &mut cache, &self.config_dir, &stop, &mut save).map_err(
                    |error| match error {
                        super::hls_task::HlsPostProcessError::Decryption(message) => message,
                    },
                )
            }
            StreamingTaskContext::Dash(_) => Ok(()),
        }
    }

    fn assemble(&self) {
        if self.stopped() {
            return;
        }
        self.report_finished();
        self.context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_assembling(true);
        let id = self.id();
        self.host.on_assemble_start(id);
        let tmp_file = self.output_file();
        let temp_folder = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .temp_folder()
            .to_string();
        if PlaylistFolder::new(&temp_folder).is_built() {
            self.publish_playlist_folder();
            return;
        }
        let already_muxed = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .completed()
            && tmp_file.exists();
        if !already_muxed {
            if let Err(message) = self.post_process() {
                if self.stopped() {
                    return;
                }
                let error = if is_out_of_space(Some(&message)) {
                    DownloadError::DiskSpaceError
                } else {
                    DownloadError::DecryptionError
                };
                self.host.on_download_failed(id, error);
                return;
            }
            if let Some(parent) = tmp_file.parent() {
                if fs::create_dir_all(parent).is_err() {
                    self.host
                        .on_download_failed(id, DownloadError::OutputWriteError);
                    return;
                }
            }
            {
                let info = self.segment_info();
                self.muxer.set_segment_info(info);
                self.muxer
                    .set_keep_original_format(self.keep_original_format);
            }
            let separate = self
                .context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .has_separate_streams();
            let ret = if separate {
                self.assemble_streams(&tmp_file)
            } else {
                self.assemble_single(&tmp_file)
            };
            if self.stopped() {
                return;
            }
            if !ret {
                let error = self
                    .assemble_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .or_else(|| self.muxer.last_error());
                if is_out_of_space(error.as_deref()) {
                    self.host
                        .on_download_failed(id, DownloadError::DiskSpaceError);
                } else {
                    self.keep_as_files(&tmp_file);
                }
                return;
            }
            let (container, kind) = (self.muxer.output_container(), self.muxer.output_kind());
            self.context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_muxed_container(container);
            *self.note.lock().unwrap_or_else(|e| e.into_inner()) = match kind {
                OutputKind::TsFallback => Some(AssemblyNote::TsFallback),
                OutputKind::AsIs => Some(AssemblyNote::AsIs),
                OutputKind::Remuxed => None,
            };
        }
        self.throttle.disable();
        let (container, download_type) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            (context.muxed_container(), context.download_type())
        };
        let result = self.host.commit_output_file_with_container(
            id,
            &tmp_file,
            download_type,
            container.as_deref(),
        );
        match result {
            CommitResult::Failed(error) => {
                if self.stopped() || error == DownloadError::Cancelled {
                    return;
                }
                self.context
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_disk_error(true);
                self.save_context();
                self.host.on_download_failed(id, error);
            }
            CommitResult::Success {
                file_name,
                output_dir,
            } => {
                self.save_context();
                self.save_subtitle(&output_dir, &file_name);
                self.cleanup();
                let size = file_size(&Path::new(&output_dir).join(&file_name));
                let note = *self.note.lock().unwrap_or_else(|e| e.into_inner());
                self.host.on_download_success(&FinalInfo {
                    id,
                    file_size: size,
                    final_file_name: file_name,
                    final_output_folder: output_dir,
                    failed_files: 0,
                    note,
                    note_detail: None,
                });
            }
        }
    }

    fn is_mp4(&self) -> bool {
        let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
        context.chunks().iter().any(|chunk| {
            if let Some(content_type) = chunk.content_type() {
                if content_type.contains("mp4") {
                    return true;
                }
            }
            let ext = file_ext_from_url(&chunk.url);
            ext.ends_with(".mp4")
                || ext.ends_with(".m4s")
                || ext.ends_with(".m4v")
                || ext.ends_with(".fmp4")
        })
    }

    fn on_assemble_progress(&self, progress: i32) {
        if self.stopped() {
            return;
        }
        if self.last_assemble_progress.swap(progress, Ordering::SeqCst) == progress {
            return;
        }
        self.host.on_assemble_progress(self.id(), progress);
    }

    fn assemble_streams(&self, output: &Path) -> bool {
        let (audio, video, temp_folder, independent, discontinuous) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            let temp_folder = context.temp_folder();
            let audio: Vec<String> = context
                .chunks()
                .iter()
                .filter(|chunk| chunk.tag == "AUDIO")
                .map(|chunk| chunk_temp_path_in(temp_folder, chunk))
                .collect();
            let video: Vec<String> = context
                .chunks()
                .iter()
                .filter(|chunk| chunk.tag == "VIDEO")
                .map(|chunk| chunk_temp_path_in(temp_folder, chunk))
                .collect();
            (
                audio,
                video,
                context.temp_folder().to_string(),
                context.is_independent_segment(),
                context.has_discontinuity(),
            )
        };
        let is_mp4 = self.is_mp4();
        let mut progress = |value: i32| self.on_assemble_progress(value);
        let ok = self.muxer.mux_streams(
            &audio,
            &video,
            output,
            &mut progress,
            &temp_folder,
            independent,
            is_mp4,
            discontinuous,
        );
        if ok {
            self.context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_completed(true);
        }
        ok
    }

    fn assemble_single(&self, output: &Path) -> bool {
        let (temp_files, temp_folder, independent, discontinuous) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            let folder = context.temp_folder();
            let files: Vec<String> = context
                .chunks()
                .iter()
                .filter(|chunk| chunk.tag != SUBS_TAG)
                .map(|chunk| chunk_temp_path_in(folder, chunk))
                .collect();
            (
                files,
                context.temp_folder().to_string(),
                context.is_independent_segment(),
                context.has_discontinuity(),
            )
        };
        let is_mp4 = self.is_mp4();
        let mut progress = |value: i32| self.on_assemble_progress(value);
        let ok = self.muxer.mux(
            &temp_files,
            output,
            &mut progress,
            &temp_folder,
            independent,
            is_mp4,
            discontinuous,
        );
        if ok {
            self.context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_completed(true);
        }
        ok
    }

    /// 上游 `saveSubtitle`：字幕分段经 WebVTT 转 SRT 写 `<视频名>.<语言>.srt`，失败不影响视频。
    fn save_subtitle(&self, output_dir: &str, video_file_name: &str) {
        let Some(track) = &self.subtitle else {
            return;
        };
        let (chunks, download_type, timeline_start) = {
            let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
            let mut chunks: Vec<Arc<StreamingChunk>> = context
                .chunks()
                .iter()
                .filter(|chunk| chunk.tag == SUBS_TAG)
                .cloned()
                .collect();
            chunks.sort_by_key(|chunk| chunk.sequence);
            let timeline_start = self.muxer.timeline_start_sec();
            (chunks, context.download_type(), timeline_start)
        };
        if chunks.is_empty() {
            return;
        }
        if chunks
            .iter()
            .any(|chunk| chunk.status() != ChunkStatus::Finished)
        {
            return;
        }
        let texts: Vec<String> = chunks
            .iter()
            .map(|chunk| {
                let path = self.chunk_temp_file_name(chunk);
                let bytes = fs::read(path).unwrap_or_default();
                String::from_utf8_lossy(&bytes).into_owned()
            })
            .collect();
        let srt = to_srt(&texts, timeline_start, download_type == DownloadType::Hls);
        if srt.is_empty() {
            return;
        }
        let name = subtitle_file_name(video_file_name, &track.language);
        let bytes = srt_bytes(&srt);
        if let Ok(mut file) = fs::File::create(Path::new(output_dir).join(name)) {
            let _ = file.write_all(&bytes);
        }
    }

    fn segment_info(&self) -> BTreeMap<String, SegmentInfo> {
        let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
        let temp_folder = context.temp_folder();
        context
            .chunks()
            .iter()
            .filter(|chunk| chunk.tag != SUBS_TAG)
            .map(|chunk| {
                (
                    chunk_temp_path_in(temp_folder, chunk),
                    SegmentInfo {
                        duration: chunk.duration,
                        section: chunk.discontinuity,
                        init: chunk.init,
                    },
                )
            })
            .collect()
    }

    fn segments(&self, tag: Option<&str>) -> Vec<PlaylistSegment> {
        let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
        let temp_folder = context.temp_folder();
        context
            .chunks()
            .iter()
            .filter(|chunk| {
                chunk.tag != SUBS_TAG && tag.map(|wanted| chunk.tag == wanted).unwrap_or(true)
            })
            .map(|chunk| PlaylistSegment {
                file: PathBuf::from(chunk_temp_path_in(temp_folder, chunk)),
                duration: chunk.duration,
                section: chunk.discontinuity,
                init: chunk.init,
            })
            .collect()
    }

    /// 上游 `keepAsFiles`：合并失败但尽量保底——播放列表文件夹或旁挂文件，都不行报 MuxError。
    fn keep_as_files(&self, tmp_file: &Path) {
        let separate = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_separate_streams();
        let video = self.segments(if separate { Some("VIDEO") } else { None });
        let audio = if separate {
            self.segments(Some("AUDIO"))
        } else {
            Vec::new()
        };
        let temp_folder = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .temp_folder()
            .to_string();
        let mut folder = PlaylistFolder::new(&temp_folder);
        let all: Vec<PlaylistSegment> = video.iter().chain(audio.iter()).cloned().collect();
        if folder.can_carry(&all) && folder.build(&video, &audio) {
            self.publish_playlist_folder();
            return;
        }
        if self.stopped() {
            return;
        }
        if self.publish_side_by_side(tmp_file, &video, &audio) {
            return;
        }
        self.host
            .on_download_failed(self.id(), DownloadError::MuxError);
    }

    fn publish_playlist_folder(&self) {
        let temp_folder = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .temp_folder()
            .to_string();
        let folder = PlaylistFolder::new(&temp_folder);
        let size = fs::read_dir(&folder.dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| file_size(&entry.path()))
                    .sum::<i64>()
            })
            .unwrap_or(0);
        let download_type = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .download_type();
        match self
            .host
            .commit_output_folder(self.id(), &folder.dir, PLAYLIST_ENTRY, download_type)
        {
            CommitResult::Failed(error) => {
                if self.stopped() || error == DownloadError::Cancelled {
                    return;
                }
                self.host.on_download_failed(self.id(), error);
            }
            CommitResult::Success {
                file_name,
                output_dir,
            } => {
                self.save_context();
                self.save_subtitle(&output_dir, &file_name);
                self.cleanup();
                self.host.on_download_success(&FinalInfo {
                    id: self.id(),
                    file_size: size,
                    final_file_name: file_name,
                    final_output_folder: output_dir,
                    failed_files: 0,
                    note: Some(AssemblyNote::PlaylistFolder),
                    note_detail: None,
                });
            }
        }
    }

    /// 上游 `publishSideBySide`：无法拼播放列表时逐轨（或逐片）分别发布。
    fn publish_side_by_side(
        &self,
        tmp_file: &Path,
        video: &[PlaylistSegment],
        audio: &[PlaylistSegment],
    ) -> bool {
        let groups: Vec<(Vec<PathBuf>, String)> = if !audio.is_empty() {
            vec![
                (
                    video.iter().map(|s| s.file.clone()).collect(),
                    String::new(),
                ),
                (
                    audio.iter().map(|s| s.file.clone()).collect(),
                    "audio".to_string(),
                ),
            ]
        } else {
            video
                .iter()
                .enumerate()
                .map(|(index, segment)| {
                    (
                        vec![segment.file.clone()],
                        if index == 0 {
                            String::new()
                        } else {
                            format!("part{}", index + 1)
                        },
                    )
                })
                .collect()
        };
        if groups.is_empty() || groups.iter().any(|(files, _)| files.is_empty()) {
            return false;
        }
        if groups.iter().any(|(files, _)| {
            let first = &files[0];
            foreign(first).is_none() && locate(first).is_none()
        }) {
            return false;
        }
        let run = || -> Option<bool> {
            join_into(&groups[0].0, tmp_file).ok()?;
            let download_type = self
                .context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .download_type();
            let first_ext = extension_of(&groups[0].0[0]);
            let res = self.host.commit_output_file_with_container(
                self.id(),
                tmp_file,
                download_type,
                Some(&first_ext),
            );
            let CommitResult::Success {
                file_name,
                output_dir,
            } = res
            else {
                return Some(false);
            };
            let temp_folder = self
                .context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .temp_folder()
                .to_string();
            let mut others = Vec::new();
            let mut all_published = true;
            for (files, suffix) in &groups[1..] {
                let ext = extension_of(&files[0]);
                let joined = PathBuf::from(&temp_folder).join(format!("side-{suffix}.{ext}"));
                if join_into(files, &joined).is_err() {
                    return None;
                }
                match self
                    .host
                    .commit_sidecar(self.id(), &joined, &output_dir, &file_name, suffix)
                {
                    Some(name) => others.push(name),
                    None => all_published = false,
                }
            }
            self.save_context();
            if all_published {
                self.cleanup();
            }
            let size = file_size(&Path::new(&output_dir).join(&file_name));
            self.host.on_download_success(&FinalInfo {
                id: self.id(),
                file_size: size,
                final_file_name: file_name,
                final_output_folder: output_dir,
                failed_files: 0,
                note: Some(AssemblyNote::SeparateFiles),
                note_detail: Some(others.join(", ")),
            });
            Some(true)
        };
        run().unwrap_or(false)
    }

    fn cleanup(&self) {
        let temp_folder = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .temp_folder()
            .to_string();
        let _ = fs::remove_dir_all(temp_folder);
    }
}

fn join_into(files: &[PathBuf], output: &Path) -> std::io::Result<()> {
    let mut out = fs::File::create(output)?;
    let mut buffer = vec![0u8; 256 * 1024];
    for file in files {
        let mut input = fs::File::open(file)?;
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            out.write_all(&buffer[..read])?;
        }
    }
    out.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::hls_task::{
        chunk_temp_file_name, make_hls_context as base_make_hls_context, HlsTaskSpec,
    };
    use crate::engines::xdm::models::HeaderMap;
    use crate::engines::xdm::response::{HttpResponseMeta, HttpResponseReader};
    use crate::engines::xdm::retriever::XdmClientError;
    use crate::engines::xdm::state::save_hls_state;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::atomic::AtomicU64;

    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xdm-stream-task-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct FakeClient {
        routes: HashMap<String, Vec<u8>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeClient {
        fn new(routes: Vec<(&str, Vec<u8>)>) -> Arc<Self> {
            Arc::new(Self {
                routes: routes
                    .into_iter()
                    .map(|(url, body)| (url.to_string(), body))
                    .collect(),
                calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl XdmHttpClient for FakeClient {
        fn get_response(
            &self,
            _url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            _start: i64,
            _end: Option<i64>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            Err(XdmClientError::Network("unused".into()))
        }

        fn get_response_range(
            &self,
            url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            _range: Option<(i64, Option<i64>)>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            self.calls.lock().unwrap().push(url.to_string());
            let body = self
                .routes
                .get(url)
                .cloned()
                .ok_or_else(|| XdmClientError::Network(format!("404 {url}")))?;
            Ok(HttpResponseReader::new(
                HttpResponseMeta {
                    status_code: 200,
                    content_length: Some(body.len() as i64),
                    final_url: None,
                    content_disposition: None,
                    content_type: Some("video/mp2t".into()),
                    last_modified_millis: None,
                    validator: None,
                    headers: HashMap::new(),
                },
                Box::new(Cursor::new(body)),
            ))
        }
    }

    struct FakeMuxer {
        fail: bool,
        joined: Mutex<Vec<String>>,
        output_container: Option<String>,
        kind: OutputKind,
        timeline_start: Option<f64>,
    }

    impl FakeMuxer {
        fn ok() -> Self {
            Self {
                fail: false,
                joined: Mutex::new(Vec::new()),
                output_container: None,
                kind: OutputKind::Remuxed,
                timeline_start: None,
            }
        }
    }

    impl Muxer for FakeMuxer {
        fn mux(
            &self,
            segments: &[String],
            output: &Path,
            progress: &mut dyn FnMut(i32),
            _temp_dir: &str,
            _independent_segment: bool,
            _is_mp4: bool,
            _discontinuous: bool,
        ) -> bool {
            *self.joined.lock().unwrap() = segments.to_vec();
            progress(50);
            if self.fail {
                return false;
            }
            let mut out = Vec::new();
            for segment in segments {
                out.extend(fs::read(segment).unwrap_or_default());
            }
            fs::write(output, out).unwrap();
            progress(100);
            true
        }

        fn mux_two_files(
            &self,
            _file1: &str,
            _file2: &str,
            _output: &Path,
            _progress: &mut dyn FnMut(i32),
            _temp_dir: &str,
        ) -> bool {
            false
        }

        fn mux_streams(
            &self,
            audio_segments: &[String],
            video_segments: &[String],
            output: &Path,
            progress: &mut dyn FnMut(i32),
            _temp_dir: &str,
            _independent_segment: bool,
            _is_mp4: bool,
            _discontinuous: bool,
        ) -> bool {
            let mut segments = video_segments.to_vec();
            segments.extend(audio_segments.iter().cloned());
            self.mux(&segments, output, progress, "", false, true, false)
        }

        fn stop(&self) {}

        fn timeline_start_sec(&self) -> Option<f64> {
            self.timeline_start
        }

        fn output_container(&self) -> Option<String> {
            self.output_container.clone()
        }

        fn output_kind(&self) -> OutputKind {
            self.kind
        }
    }

    #[derive(Default)]
    struct HostState {
        inits: Vec<(InitInfo, DownloadType)>,
        progresses: Vec<ProgressInfo>,
        assemble_starts: Vec<i64>,
        assemble_progress: Vec<i32>,
        successes: Vec<FinalInfo>,
        failures: Vec<DownloadError>,
        paused: Vec<PauseEvent>,
        committed_container: Vec<Option<String>>,
        sidecars: Vec<String>,
        final_dir: PathBuf,
        final_name: String,
        use_output_file: bool,
    }

    struct FakeHost {
        state: Mutex<HostState>,
        done: (Mutex<bool>, Condvar),
    }

    impl FakeHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(HostState::default()),
                done: (Mutex::new(false), Condvar::new()),
            })
        }

        fn wait_done(&self) {
            let (lock, cv) = &self.done;
            let guard = lock.lock().unwrap();
            let (guard, _) = cv
                .wait_timeout_while(guard, Duration::from_secs(10), |done| !*done)
                .unwrap();
            assert!(*guard, "task did not finish");
        }

        fn mark_done(&self) {
            let (lock, cv) = &self.done;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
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

        fn on_download_init(&self, data: &InitInfo, download_type: DownloadType) {
            self.state
                .lock()
                .unwrap()
                .inits
                .push((data.clone(), download_type));
        }

        fn on_download_progress(&self, event: &ProgressInfo) {
            self.state.lock().unwrap().progresses.push(event.clone());
        }

        fn on_download_success(&self, event: &FinalInfo) {
            self.state.lock().unwrap().successes.push(event.clone());
            self.mark_done();
        }

        fn on_download_failed(&self, _id: i64, error: DownloadError) {
            self.state.lock().unwrap().failures.push(error);
            self.mark_done();
        }

        fn on_download_paused(&self, _id: i64, event: PauseEvent) {
            self.state.lock().unwrap().paused.push(event);
            self.mark_done();
        }

        fn on_assemble_start(&self, id: i64) {
            self.state.lock().unwrap().assemble_starts.push(id);
        }

        fn on_assemble_progress(&self, _id: i64, progress: i32) {
            self.state.lock().unwrap().assemble_progress.push(progress);
        }

        fn prepare_for_writing(&self, folder: &Path) -> bool {
            fs::create_dir_all(folder).is_ok()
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
            self.commit_output_file_with_container(_id, part, _download_type, None)
        }

        fn commit_output_file_with_container(
            &self,
            _id: i64,
            part: &Path,
            _download_type: DownloadType,
            container: Option<&str>,
        ) -> CommitResult {
            let mut state = self.state.lock().unwrap();
            state
                .committed_container
                .push(container.map(str::to_string));
            let dir = state.final_dir.clone();
            let name = state.final_name.clone();
            let target = dir.join(&name);
            if fs::rename(part, target).is_err() {
                return CommitResult::Failed(DownloadError::OutputWriteError);
            }
            CommitResult::Success {
                file_name: name,
                output_dir: dir.to_string_lossy().into_owned(),
            }
        }

        fn commit_sidecar(
            &self,
            _id: i64,
            file: &Path,
            output_dir: &str,
            main_file_name: &str,
            suffix: &str,
        ) -> Option<String> {
            let dot = main_file_name.rfind('.').unwrap_or(main_file_name.len());
            let name = format!(
                "{}.{}.{}",
                &main_file_name[..dot],
                suffix,
                extension_of(file)
            );
            fs::rename(file, Path::new(output_dir).join(&name)).ok()?;
            self.state.lock().unwrap().sidecars.push(name.clone());
            Some(name)
        }

        fn commit_output_folder(
            &self,
            _id: i64,
            folder: &Path,
            _entry: &str,
            _download_type: DownloadType,
        ) -> CommitResult {
            let state = self.state.lock().unwrap();
            let dir = state.final_dir.clone();
            let name = state.final_name.clone();
            if fs::create_dir_all(&dir).is_err() {
                return CommitResult::Failed(DownloadError::OutputWriteError);
            }
            if let Ok(entries) = fs::read_dir(folder) {
                for entry in entries.flatten() {
                    let target = dir.join(entry.file_name());
                    if fs::rename(entry.path(), target).is_err() {
                        return CommitResult::Failed(DownloadError::OutputWriteError);
                    }
                }
            }
            CommitResult::Success {
                file_name: name,
                output_dir: dir.to_string_lossy().into_owned(),
            }
        }

        fn output_file(
            &self,
            _id: i64,
            _download_type: DownloadType,
            ext: &str,
        ) -> Option<PathBuf> {
            let state = self.state.lock().unwrap();
            if !state.use_output_file {
                return None;
            }
            Some(state.final_dir.join(format!(".part{ext}")))
        }
    }

    fn make_hls_context(id: i64, temp: &Path, chunks: Vec<Arc<StreamingChunk>>) -> HlsTaskContext {
        let config = temp.to_string_lossy().into_owned();
        let spec = HlsTaskSpec {
            id,
            temp_dir: config.clone(),
            url: "https://cdn/master.m3u8".into(),
            audio_url: None,
            audio_only: false,
            independent: false,
            headers: None,
            cookie: None,
            subtitle_playlist_url: None,
        };
        let mut context = base_make_hls_context(&spec, &config);
        context.chunks = chunks;
        context.init.store(true, Ordering::SeqCst);
        context
    }

    fn write_chunk(context: &HlsTaskContext, chunk: &StreamingChunk, bytes: &[u8]) -> String {
        let path = chunk_temp_file_name(context, chunk);
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn hls_single_stream_downloads_muxes_commits_and_cleans_temp() {
        let root = temp_dir("hls-ok");
        let temp = root.join("temp");
        let out_dir = root.join("out");
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let first =
            Arc::new(StreamingChunk::new(1, 0, "https://cdn/seg1.ts", "VIDEO").with_duration(2.0));
        let second =
            Arc::new(StreamingChunk::new(2, 1, "https://cdn/seg2.ts", "VIDEO").with_duration(3.0));
        let client = FakeClient::new(vec![
            ("https://cdn/seg1.ts", b"AAA".to_vec()),
            ("https://cdn/seg2.ts", b"BBB".to_vec()),
        ]);
        let host = FakeHost::new();
        {
            let mut state = host.state.lock().unwrap();
            state.final_dir = out_dir.clone();
            state.final_name = "movie.mp4".into();
            state.use_output_file = true;
        }
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let context = make_hls_context(41, &temp, vec![Arc::clone(&first), Arc::clone(&second)]);
        let task = StreamingDownloaderTask::new_hls(
            context,
            config_dir.to_string_lossy().into_owned(),
            client,
            Box::new(FakeMuxer::ok()),
            host.clone(),
            CoreConfig::with_max_segments(2),
            2,
            RetryTimings::default(),
            0,
            None,
            false,
            None,
        );
        task.start();
        host.wait_done();
        let state = host.state.lock().unwrap();
        assert!(state.failures.is_empty(), "failures: {:?}", state.failures);
        assert_eq!(state.successes.len(), 1);
        assert_eq!(state.successes[0].final_file_name, "movie.mp4");
        assert_eq!(state.successes[0].file_size, 6);
        // 流式进度事件把分段总长带给宿主，供任务卡展示 done / total。
        assert!(state
            .progresses
            .iter()
            .any(|progress| progress.total_size == Some(6)));
        assert_eq!(fs::read(out_dir.join("movie.mp4")).unwrap(), b"AAABBB");
        assert!(state.assemble_starts.contains(&41));
        assert!(state.assemble_progress.contains(&50));
        assert_eq!(state.progresses.last().unwrap().progress, 100);
        assert!(!temp.exists(), "temp folder should be cleaned");
        drop(task);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn subtitle_chunks_are_saved_beside_video_and_never_fail_it() {
        let root = temp_dir("subtitle");
        let temp = root.join("temp");
        let out_dir = root.join("out");
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let video = Arc::new(StreamingChunk::new(1, 0, "https://cdn/v.ts", "VIDEO"));
        let sub = Arc::new(StreamingChunk::new(2, 0, "https://cdn/s.vtt", SUBS_TAG));
        let context = make_hls_context(42, &temp, vec![Arc::clone(&video), Arc::clone(&sub)]);
        write_chunk(
            &context,
            &sub,
            b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello",
        );
        sub.set_status(ChunkStatus::Finished);
        let client = FakeClient::new(vec![("https://cdn/v.ts", b"VIDEO".to_vec())]);
        let host = FakeHost::new();
        {
            let mut state = host.state.lock().unwrap();
            state.final_dir = out_dir.clone();
            state.final_name = "movie.mp4".into();
            state.use_output_file = true;
        }
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let subtitle = SubtitleTrack {
            name: "English".into(),
            language: "en".into(),
            segments: Vec::new(),
            is_default: true,
            forced: false,
        };
        let task = StreamingDownloaderTask::new_hls(
            context,
            config_dir.to_string_lossy().into_owned(),
            client,
            Box::new(FakeMuxer::ok()),
            host.clone(),
            CoreConfig::with_max_segments(2),
            2,
            RetryTimings::default(),
            0,
            Some(subtitle),
            false,
            None,
        );
        task.start();
        host.wait_done();
        let state = host.state.lock().unwrap();
        assert!(state.failures.is_empty());
        assert_eq!(state.successes.len(), 1);
        let srt = fs::read(out_dir.join("movie.en.srt")).unwrap();
        assert_eq!(&srt[..3], &[0xEF, 0xBB, 0xBF]);
        assert!(String::from_utf8_lossy(&srt[3..]).contains("00:00:01,000 --> 00:00:02,000"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_chunk_reports_error_and_does_not_assemble() {
        let root = temp_dir("fail");
        let temp = root.join("temp");
        let out_dir = root.join("out");
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let chunk = Arc::new(StreamingChunk::new(1, 0, "https://cdn/missing.ts", "VIDEO"));
        let context = make_hls_context(43, &temp, vec![chunk]);
        let client = FakeClient::new(vec![]);
        let host = FakeHost::new();
        {
            let mut state = host.state.lock().unwrap();
            state.final_dir = out_dir.clone();
            state.final_name = "x.mp4".into();
            state.use_output_file = true;
        }
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let task = StreamingDownloaderTask::new_hls(
            context,
            config_dir.to_string_lossy().into_owned(),
            client,
            Box::new(FakeMuxer::ok()),
            host.clone(),
            CoreConfig::with_max_segments(1),
            0,
            RetryTimings {
                stall_ms: 20,
                budget_ms: 50,
                max_wait_ms: 20,
                first_backoff_ms: 5,
                max_backoff_ms: 5,
                step_ms: 5,
            },
            0,
            None,
            false,
            None,
        );
        task.start();
        host.wait_done();
        let state = host.state.lock().unwrap();
        assert!(state.successes.is_empty());
        assert_eq!(state.failures.len(), 1);
        assert_ne!(state.failures[0], DownloadError::InternalError);
        assert!(state.assemble_starts.is_empty());
        drop(state);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_mux_keeps_ts_segments_as_playlist_folder() {
        let root = temp_dir("fallback");
        let temp = root.join("temp");
        let out_dir = root.join("out");
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let chunk =
            Arc::new(StreamingChunk::new(1, 0, "https://cdn/seg.ts", "VIDEO").with_duration(2.0));
        let context = make_hls_context(44, &temp, vec![Arc::clone(&chunk)]);
        let mut ts = vec![0x47, 0x1F, 0xFF, 0x10];
        ts.extend(std::iter::repeat_n(0xFFu8, 184));
        for _ in 1..6 {
            ts.extend_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
            ts.extend(std::iter::repeat_n(0xFFu8, 184));
        }
        write_chunk(&context, &chunk, &ts);
        chunk.set_status(ChunkStatus::Finished);
        let client = FakeClient::new(vec![]);
        let host = FakeHost::new();
        {
            let mut state = host.state.lock().unwrap();
            state.final_dir = out_dir.clone();
            state.final_name = "movie.m3u8".into();
            state.use_output_file = true;
        }
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let mut muxer = FakeMuxer::ok();
        muxer.fail = true;
        let task = StreamingDownloaderTask::new_hls(
            context,
            config_dir.to_string_lossy().into_owned(),
            client,
            Box::new(muxer),
            host.clone(),
            CoreConfig::with_max_segments(1),
            0,
            RetryTimings::default(),
            0,
            None,
            false,
            None,
        );
        task.start();
        host.wait_done();
        let state = host.state.lock().unwrap();
        assert!(state.failures.is_empty());
        assert_eq!(state.successes.len(), 1);
        assert_eq!(state.successes[0].note, Some(AssemblyNote::PlaylistFolder));
        let playlist = fs::read_to_string(out_dir.join("index.m3u8")).unwrap();
        assert!(playlist.contains("#EXTM3U"));
        assert!(playlist.contains("#EXTINF:"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stop_after_completed_state_reports_paused() {
        let root = temp_dir("stop");
        let temp = root.join("temp");
        let out_dir = root.join("out");
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let context = make_hls_context(45, &temp, vec![]);
        let host = FakeHost::new();
        {
            let mut state = host.state.lock().unwrap();
            state.final_dir = out_dir.clone();
            state.final_name = "x.mp4".into();
        }
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let task = StreamingDownloaderTask::new_hls(
            context,
            config_dir.to_string_lossy().into_owned(),
            FakeClient::new(vec![]),
            Box::new(FakeMuxer::ok()),
            host.clone(),
            CoreConfig::with_max_segments(1),
            0,
            RetryTimings::default(),
            0,
            None,
            false,
            None,
        );
        task.start();
        host.wait_done();
        task.stop();
        // stop 的暂停回调是异步上报的，等待到状态出现。
        for _ in 0..100 {
            if !host.state.lock().unwrap().paused.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            host.state.lock().unwrap().paused,
            vec![PauseEvent::PausedByUser]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dash_saves_default_container_extension_and_reports_init() {
        let root = temp_dir("dash");
        let temp = root.join("temp");
        let out_dir = root.join("out");
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let video = Arc::new(StreamingChunk::new(1, 0, "https://cdn/v.m4s", "VIDEO"));
        let audio = Arc::new(StreamingChunk::new(2, 0, "https://cdn/a.m4s", "AUDIO"));
        let temp_str = temp.to_string_lossy().into_owned();
        fs::write(chunk_temp_path_in(&temp_str, &video), b"VVV").unwrap();
        fs::write(chunk_temp_path_in(&temp_str, &audio), b"AAA").unwrap();
        video.set_status(ChunkStatus::Finished);
        audio.set_status(ChunkStatus::Finished);
        let context = DashTaskContext::new(
            46,
            vec![Arc::clone(&video), Arc::clone(&audio)],
            &temp_str,
            "46.mp4",
            "https://cdn/manifest.mpd",
            "audio/mp4",
            "video/mp4",
        );
        context.has_separate_streams.store(true, Ordering::SeqCst);
        let host = FakeHost::new();
        {
            let mut state = host.state.lock().unwrap();
            state.final_dir = out_dir.clone();
            state.final_name = "movie.mp4".into();
            state.use_output_file = true;
        }
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let task = StreamingDownloaderTask::new_dash(
            context,
            config_dir.to_string_lossy().into_owned(),
            FakeClient::new(vec![]),
            Box::new(FakeMuxer::ok()),
            host.clone(),
            CoreConfig::with_max_segments(2),
            0,
            RetryTimings::default(),
            0,
            None,
        );
        task.start();
        host.wait_done();
        let state = host.state.lock().unwrap();
        assert!(state.failures.is_empty(), "failures: {:?}", state.failures);
        assert_eq!(state.successes.len(), 1);
        assert_eq!(state.inits.len(), 1);
        assert_eq!(state.inits[0].1, DownloadType::Dash);
        assert_eq!(state.inits[0].0.video_ext.as_deref(), Some(".mp4"));
        assert_eq!(fs::read(out_dir.join("movie.mp4")).unwrap(), b"VVVAAA");
        drop(state);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn streaming_progress_reports_bytes_and_slots() {
        let tracker = ProgressTracker::new(false);
        let chunk = Arc::new(
            StreamingChunk::new(1, 0, "https://cdn/a.ts", "VIDEO").with_byte_range(Some((0, 1000))),
        );
        chunk.downloaded.store(250, Ordering::SeqCst);
        chunk.set_status(ChunkStatus::Downloading);
        thread::sleep(Duration::from_millis(5));
        assert!(tracker.update_streaming(250, None, std::slice::from_ref(&chunk), 0));
        assert_eq!(tracker.stream_downloaded_bytes(), 250);
        assert_eq!(tracker.progress(), 25);
        assert_eq!(tracker.segment_data().len(), 1);
        tracker.finish_streaming(&[chunk]);
        assert_eq!(tracker.slot_data()[0].status, ChunkStatus::Finished);
        let _ = now_millis();
        let _ = save_hls_state;
    }
}
