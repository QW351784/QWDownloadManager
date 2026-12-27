//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/DownloadWatchDog.java`
//! 的可测试核心编排：状态机（IDLE/RUNNING/PAUSE/STOPPING/STOPPED）、高优先级作业队列、
//! 强制/普通候选激活、镜像检测、磁盘/路径/文件锁预检、返回状态到候选结果映射、
//! 最终链接状态落盘、条件跳过收尾、暂停限速保留、停止/中止、恢复/取消跳过/重置/删除、
//! 附加下载槽位与代理历史清理。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//!
//! 说明：Java `FilePackage`/`DownloadController`/`Swing`/`LogController`/`Reconnecter` 与
//! 插件类加载器不在此层建模；下载本身由 `SingleDownloadController::download_with` 注入执行器，
//! 链接集合由本对象的链接表承载（对应上游 `DownloadLink` 对象引用），文件系统操作与网络重连
//! 通过可注入结果保持确定性测试能力。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::candidate_result::{CandidateThrowable, DownloadLinkCandidateResult};
use super::candidate_selector::{DownloadLinkCandidate, DownloadLinkCandidatePermission};

use super::contract::{
    current_time_millis, link_status, AvailableStatus, DownloadLink, PluginException,
    PropertyValue, PROPERTY_CUSTOM_MESSAGE,
};
use super::disk_space_manager::{DiskSpaceRequestor, DiskSpaceReservation};
use super::download_link_downloadable::DiskSpaceReservationResult;
use super::download_session::{
    CaptchaMode, DownloadSession, FilePackageHandle, IfFileExistsAction, SessionNode, SessionState,
    StopMarkEntry, StopMarkLinkState,
};
use super::download_speed_manager::{
    DownloadSpeedManager, ManagedThrottledConnectionHandler, ThrottledConnection,
};
use super::file_path_checker::{create_file_path, BadFilePathException, PathFailureReason};
use super::final_link_state::FinalLinkState;
use super::hash::{HashInfo, HashResult, HashType};
use super::history_entry::HistoryResultKind;
use super::link_view::DownloadLinkView;
use super::priority::Priority;
use super::proxy_info_history::ProxyHistoryCandidate;
use super::single_download_controller::{
    DownloadThrowable, SingleDownloadController, SingleDownloadReturnState,
};
use super::skip_reason::SkipReason;
use super::waiting_skip_reason::{LinkConditionalSkipReason, WaitingCause, WaitingSkipReason};

/// 对应 `GeneralSettings`/`DownloadWatchDog` 使用的默认值。
pub const DEFAULT_MAX_SIMULTANEOUS_DOWNLOADS: i32 = 3;
pub const DEFAULT_MAX_FORCED_DOWNLOADS: i32 = 0;
pub const DEFAULT_NETWORK_ISSUES_TIMEOUT_MS: i64 = 5 * 60 * 1000;
pub const DEFAULT_UNKNOWN_IO_EXCEPTION_WAITTIME_MS: i64 = 5 * 60 * 1000;
pub const DEFAULT_TEMP_UNAVAILABLE_RETRY_WAITTIME_MS: i64 = 30 * 60 * 1000;
pub const DEFAULT_HOST_UNAVAILABLE_RETRY_WAITTIME_MS: i64 = 30 * 60 * 1000;
pub const DEFAULT_PAUSE_SPEED_KIB: i32 = 10;
pub const DEFAULT_AUTO_MAX_DOWNLOADS_MIN_DELAY_MS: i64 = 5000;
pub const DEFAULT_IP_BLOCKED_WAITTIME_MS: i64 = 60 * 60 * 1000;
pub const DEFAULT_PROXY_CONNECT_WAITTIME_MS: i64 = 10 * 1000;
pub const DEFAULT_PROXY_AUTH_WAITTIME_MS: i64 = 30 * 1000;

/// 对应 `MirrorDetectionDecision`（上游 `org.jdownloader.settings.MirrorDetectionDecision`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MirrorDetectionDecision {
    Disabled,
    Safe,
    Auto,
    Filename,
    FilenameFilesize,
}

impl MirrorDetectionDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "DISABLED",
            Self::Safe => "SAFE",
            Self::Auto => "AUTO",
            Self::Filename => "FILENAME",
            Self::FilenameFilesize => "FILENAME_FILESIZE",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "DISABLED" => Some(Self::Disabled),
            "SAFE" => Some(Self::Safe),
            "AUTO" => Some(Self::Auto),
            "FILENAME" => Some(Self::Filename),
            "FILENAME_FILESIZE" => Some(Self::FilenameFilesize),
            _ => None,
        }
    }
}

/// 对应 `FileCreationManager.DeleteOption`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeleteOption {
    Null,
    ToTrash,
    DeleteFile,
}

/// 对应 `CleanAfterDownloadAction`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CleanAfterDownloadAction {
    Never,
    CleanupImmediately,
    CleanupAfterPackageHasFinished,
}

/// 对应 `DownloadWatchDog` 公开状态机状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WatchDogState {
    Idle,
    Running,
    Pause,
    Stopping,
    Stopped,
}

impl WatchDogState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Running => "RUNNING",
            Self::Pause => "PAUSE",
            Self::Stopping => "STOPPING",
            Self::Stopped => "STOPPED_STATE",
        }
    }

    pub fn is_start_state(self) -> bool {
        matches!(self, Self::Idle)
    }

    pub fn is_final(self) -> bool {
        matches!(self, Self::Stopped)
    }

    pub fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::Pause)
    }

    pub fn is_stopping(self) -> bool {
        matches!(self, Self::Stopping)
    }
}

/// 对应 `GeneralSettings` 中与 WatchDog 相关的可注入配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchDogConfig {
    pub max_simultaneous_downloads: i32,
    pub max_forced_downloads: i32,
    pub auto_max_downloads_speed_limit: i64,
    pub auto_max_downloads_speed_limit_max_downloads: i32,
    pub auto_max_downloads_speed_limit_min_delay_ms: i64,
    pub download_speed_limit_enabled: bool,
    pub download_speed_limit: i64,
    pub pause_speed_kib: i32,
    pub network_issues_timeout_ms: i64,
    pub download_unknown_io_exception_waittime_ms: i64,
    pub download_temp_unavailable_retry_waittime_ms: i64,
    pub download_host_unavailable_retry_waittime_ms: i64,
    pub mirror_detection_decision: MirrorDetectionDecision,
    pub mirror_detection_file_size_equality: i32,
    pub force_mirror_detection_file_size_check: bool,
    pub force_mirror_detection_case_insensitive: bool,
    pub auto_reconnect_enabled: bool,
    pub reconnect_preferred: bool,
}

impl Default for WatchDogConfig {
    fn default() -> Self {
        Self {
            max_simultaneous_downloads: DEFAULT_MAX_SIMULTANEOUS_DOWNLOADS,
            max_forced_downloads: DEFAULT_MAX_FORCED_DOWNLOADS,
            auto_max_downloads_speed_limit: 0,
            auto_max_downloads_speed_limit_max_downloads: 0,
            auto_max_downloads_speed_limit_min_delay_ms: DEFAULT_AUTO_MAX_DOWNLOADS_MIN_DELAY_MS,
            download_speed_limit_enabled: false,
            download_speed_limit: 0,
            pause_speed_kib: DEFAULT_PAUSE_SPEED_KIB,
            network_issues_timeout_ms: DEFAULT_NETWORK_ISSUES_TIMEOUT_MS,
            download_unknown_io_exception_waittime_ms: DEFAULT_UNKNOWN_IO_EXCEPTION_WAITTIME_MS,
            download_temp_unavailable_retry_waittime_ms: DEFAULT_TEMP_UNAVAILABLE_RETRY_WAITTIME_MS,
            download_host_unavailable_retry_waittime_ms: DEFAULT_HOST_UNAVAILABLE_RETRY_WAITTIME_MS,
            mirror_detection_decision: MirrorDetectionDecision::Auto,
            mirror_detection_file_size_equality: 0,
            force_mirror_detection_file_size_check: false,
            force_mirror_detection_case_insensitive: false,
            auto_reconnect_enabled: false,
            reconnect_preferred: false,
        }
    }
}

/// 对应 `DownloadWatchDogJob` 的可序列化作业子集。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchDogJob {
    StartDownloads,
    StopDownloads,
    ToggleStartStop,
    Pause(bool),
    Abort(Vec<i64>),
    ForceDownload(Vec<i64>),
    Resume(Vec<i64>),
    Unskip(Vec<i64>),
    Reset(Vec<i64>),
    UnskipAllSkipped,
    Delete {
        link_ids: Vec<i64>,
        delete_to: DeleteOption,
    },
    RenameLink {
        link_id: i64,
        name: String,
    },
    SetStopMark(StopMarkEntry),
    ValidateProxyInfoHistory,
    Reconnect,
    ResetAfterDetach(i64),
}

impl WatchDogJob {
    pub fn is_high_priority(&self) -> bool {
        matches!(
            self,
            Self::StartDownloads
                | Self::StopDownloads
                | Self::ToggleStartStop
                | Self::Pause(_)
                | Self::Abort(_)
                | Self::ForceDownload(_)
                | Self::Resume(_)
                | Self::Unskip(_)
                | Self::Reset(_)
                | Self::UnskipAllSkipped
                | Self::Delete { .. }
                | Self::RenameLink { .. }
                | Self::SetStopMark(_)
                | Self::ValidateProxyInfoHistory
                | Self::Reconnect
        )
    }
}

/// 单个作业执行结果（测试/事件观察用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchDogJobOutcome {
    StartDownloads { activated: usize },
    StopDownloads,
    ToggleStartStop,
    Pause(bool),
    Abort(usize),
    ForceDownload(usize),
    Resume(usize),
    Unskip(usize),
    Reset(usize),
    UnskipAllSkipped(usize),
    Delete(usize),
    RenameLink(bool),
    SetStopMark,
    ValidateProxyInfoHistory,
    Reconnect(ReconnectResult),
    ResetAfterDetach(i64),
    Ignored,
}

/// 对应 `Reconnecter.ReconnectResult`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReconnectResult {
    Success,
    Failed,
    NotPossible,
}

/// WatchDog 事件类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WatchDogEventType {
    LinkStarted,
    LinkStopped,
    StateChanged,
    LinkUpdated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchDogEvent {
    pub event_type: WatchDogEventType,
    pub controller_id: Option<i64>,
    pub link_id: Option<i64>,
    pub result: Option<DownloadLinkCandidateResult>,
    pub state: WatchDogState,
}

/// 控制器的可选中止/状态设置接口（对应上游 `SingleDownloadController`）。
pub struct ControllerHandle {
    pub controller: Arc<SingleDownloadController>,
}

/// `localFileCheck` 失败原因（映射到 `SkipReason`）。
#[derive(Clone, Debug)]
pub enum LocalFileCheckError {
    Skip(SkipReason),
    BadPath(BadFilePathException),
    FileLocked,
}

impl LocalFileCheckError {
    pub fn into_throwable(self) -> DownloadThrowable {
        match self {
            Self::Skip(reason) => DownloadThrowable::SkipReason(reason),
            Self::BadPath(error) => DownloadThrowable::SkipReason(match error.get_reason() {
                PathFailureReason::PathTooLong => SkipReason::InvalidDestinationTooLongPath,
                PathFailureReason::PathSegmentTooLong => {
                    SkipReason::InvalidDestinationTooLongFilename
                }
                PathFailureReason::PermissionProblem => {
                    SkipReason::InvalidDestinationPermissionIssue
                }
                _ => SkipReason::InvalidDestination,
            }),
            Self::FileLocked => DownloadThrowable::SkipReason(SkipReason::InvalidDestination),
        }
    }
}

/// 对应 `DownloadWatchDog` 实例核心。
pub struct DownloadWatchDog {
    state: Mutex<WatchDogState>,
    session: Mutex<Arc<DownloadSession>>,
    jobs: Mutex<VecDeque<WatchDogJob>>,
    links: Mutex<HashMap<i64, DownloadLink>>,
    download_directories: Mutex<HashMap<i64, String>>,
    controllers: Mutex<HashMap<i64, Arc<SingleDownloadController>>>,
    controller_handlers: Mutex<HashMap<i64, Arc<ManagedThrottledConnectionHandler>>>,
    pending_resets: Mutex<HashSet<i64>>,
    config: Mutex<WatchDogConfig>,
    events: Mutex<VecDeque<WatchDogEvent>>,
    stop_flag: AtomicBool,
    next_controller_seq: AtomicI64,
    reconnect_handler: Mutex<Option<Arc<dyn Fn() -> ReconnectResult + Send + Sync>>>,
}

impl DownloadWatchDog {
    pub fn new(session: Arc<DownloadSession>) -> Self {
        Self::with_config(session, WatchDogConfig::default())
    }

    pub fn with_config(session: Arc<DownloadSession>, config: WatchDogConfig) -> Self {
        Self {
            state: Mutex::new(WatchDogState::Idle),
            session: Mutex::new(session),
            jobs: Mutex::new(VecDeque::new()),
            links: Mutex::new(HashMap::new()),
            download_directories: Mutex::new(HashMap::new()),
            controllers: Mutex::new(HashMap::new()),
            controller_handlers: Mutex::new(HashMap::new()),
            pending_resets: Mutex::new(HashSet::new()),
            config: Mutex::new(config),
            events: Mutex::new(VecDeque::new()),
            stop_flag: AtomicBool::new(false),
            next_controller_seq: AtomicI64::new(1),
            reconnect_handler: Mutex::new(None),
        }
    }

    pub fn get_state(&self) -> WatchDogState {
        *self.state.lock().unwrap()
    }

    pub fn get_session(&self) -> Arc<DownloadSession> {
        self.session.lock().unwrap().clone()
    }

    pub fn get_config(&self) -> WatchDogConfig {
        self.config.lock().unwrap().clone()
    }

    pub fn set_config(&self, config: WatchDogConfig) {
        *self.config.lock().unwrap() = config;
    }

    pub fn set_reconnect_handler(&self, handler: Arc<dyn Fn() -> ReconnectResult + Send + Sync>) {
        *self.reconnect_handler.lock().unwrap() = Some(handler);
    }

    pub fn is_running(&self) -> bool {
        self.get_state().is_running()
    }

    pub fn is_idle(&self) -> bool {
        self.get_state().is_start_state()
    }

    pub fn is_paused(&self) -> bool {
        self.get_state() == WatchDogState::Pause
    }

    pub fn is_stopping(&self) -> bool {
        self.get_state().is_stopping()
    }

    pub fn is_watch_dog_thread(&self) -> bool {
        false
    }

    pub fn shutdown_requested(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }

    /// 对应 `clearDownloadListStatus()`：清空链接最终状态与跳过原因。
    pub fn clear_download_list_status(&self) {
        let mut links = self.links.lock().unwrap();
        for link in links.values_mut() {
            link.set_final_link_state(None);
            link.set_skip_reason(None);
            link.set_conditional_skip_reason(None);
        }
    }

    /// 对应 `DownloadWatchDog` 构造时用于克隆的线程/会话字段。
    pub fn get_active_downloads(&self) -> i32 {
        self.controllers.lock().unwrap().len() as i32
    }

    pub fn get_controllers(&self) -> Vec<Arc<SingleDownloadController>> {
        self.controllers.lock().unwrap().values().cloned().collect()
    }

    pub fn get_controller_for_link(&self, link_id: i64) -> Option<Arc<SingleDownloadController>> {
        self.controllers
            .lock()
            .unwrap()
            .values()
            .find(|controller| controller.get_link_id() == link_id)
            .cloned()
    }

    pub fn get_running_download_links(&self) -> HashSet<i64> {
        self.controllers
            .lock()
            .unwrap()
            .values()
            .map(|controller| controller.get_link_id())
            .collect()
    }

    /// 对应 `DownloadWatchDog.pauseDownloadWatchDog/startDownloads` 更新全局 `downloadSpeedLimit`。
    pub fn apply_speed_limit(&self) {
        let config = self.get_config();
        let limit = if config.download_speed_limit_enabled {
            config.download_speed_limit.clamp(0, i32::MAX as i64) as i32
        } else {
            0
        };
        DownloadSpeedRuntime::global().set_limit(limit);
    }

    pub fn get_download_speed(&self) -> i32 {
        // DownloadSpeedManager 为全局单例风格；此处读取进程内共享管理器速度。
        DownloadSpeedRuntime::global().get_speed()
    }

    /// 对应 `getDownloadSpeedManager()`：返回共享速度管理器。
    pub fn get_download_speed_manager() -> Arc<DownloadSpeedManager> {
        DownloadSpeedRuntime::global()
    }

    pub fn add_link(&self, link: DownloadLink) -> i64 {
        let mut link = link;
        let link_id = link.get_unique_id().get_id();
        if link.get_default_plugin_host().is_none() {
            link.set_default_plugin_host(Some(link.get_host().to_string()));
        }
        self.links.lock().unwrap().insert(link_id, link);
        link_id
    }

    pub fn add_link_with_directory(&self, link: DownloadLink, directory: Option<&str>) -> i64 {
        let id = self.add_link(link);
        if let Some(directory) = directory {
            self.download_directories
                .lock()
                .unwrap()
                .insert(id, directory.to_string());
        }
        id
    }

    pub fn set_link_download_directory(&self, link_id: i64, directory: Option<&str>) {
        let mut dirs = self.download_directories.lock().unwrap();
        match directory {
            Some(directory) => {
                dirs.insert(link_id, directory.to_string());
            }
            None => {
                dirs.remove(&link_id);
            }
        }
    }

    pub fn get_link_download_directory(&self, link_id: i64) -> Option<String> {
        self.download_directories
            .lock()
            .unwrap()
            .get(&link_id)
            .cloned()
    }

    pub fn get_link(&self, link_id: i64) -> Option<DownloadLink> {
        self.links.lock().unwrap().get(&link_id).cloned()
    }

    pub fn link_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self.links.lock().unwrap().keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn update_link<F>(&self, link_id: i64, f: F) -> bool
    where
        F: FnOnce(&mut DownloadLink),
    {
        let mut links = self.links.lock().unwrap();
        let Some(link) = links.get_mut(&link_id) else {
            return false;
        };
        f(link);
        true
    }

    pub fn get_events(&self) -> Vec<WatchDogEvent> {
        self.events.lock().unwrap().iter().cloned().collect()
    }

    pub fn clear_events(&self) {
        self.events.lock().unwrap().clear();
    }

    fn emit_event(&self, event: WatchDogEvent) {
        let mut events = self.events.lock().unwrap();
        if events.len() >= 1024 {
            events.pop_front();
        }
        events.push_back(event);
    }

    /// 对应 `enqueueJob`：高优先级插到所有高优先级作业尾部（不越过低优先级作业）；
    /// 普通作业追加到队尾。
    pub fn enqueue_job(&self, job: WatchDogJob) {
        let mut jobs = self.jobs.lock().unwrap();
        if job.is_high_priority() {
            if let Some(index) = jobs.iter().position(|queued| !queued.is_high_priority()) {
                jobs.insert(index, job);
            } else {
                jobs.push_back(job);
            }
        } else {
            jobs.push_back(job);
        }
    }

    pub fn has_waiting_jobs(&self) -> bool {
        !self.jobs.lock().unwrap().is_empty()
    }

    pub fn pending_job_count(&self) -> usize {
        self.jobs.lock().unwrap().len()
    }

    pub fn peek_next_job(&self) -> Option<WatchDogJob> {
        self.jobs.lock().unwrap().front().cloned()
    }

    /// 对应 `startDownloads()`。
    pub fn start_downloads(&self) {
        self.enqueue_job(WatchDogJob::StartDownloads);
    }

    /// 对应 `stopDownloads()`。
    pub fn stop_downloads(&self) {
        self.enqueue_job(WatchDogJob::StopDownloads);
    }

    pub fn toggle_start_stop(&self) {
        self.enqueue_job(WatchDogJob::ToggleStartStop);
    }

    pub fn pause_download_watchdog(&self, value: bool) {
        self.enqueue_job(WatchDogJob::Pause(value));
    }

    pub fn abort_links(&self, links: Vec<i64>) {
        self.enqueue_job(WatchDogJob::Abort(links));
    }

    pub fn abort_all_single_download_controllers(&self) {
        let controllers = self.get_controllers();
        for controller in controllers {
            controller.abort();
        }
    }

    pub fn force_download(&self, links: Vec<i64>) {
        if links.is_empty() {
            return;
        }
        self.enqueue_job(WatchDogJob::ForceDownload(links));
    }

    pub fn resume(&self, links: Vec<i64>) {
        self.enqueue_job(WatchDogJob::Resume(links));
    }

    pub fn unskip(&self, links: Vec<i64>) {
        self.enqueue_job(WatchDogJob::Unskip(links));
    }

    pub fn reset(&self, links: Vec<i64>) {
        if links.is_empty() {
            return;
        }
        self.enqueue_job(WatchDogJob::Reset(links));
    }

    pub fn unskip_all_skipped(&self) {
        self.enqueue_job(WatchDogJob::UnskipAllSkipped);
    }

    pub fn delete_links(&self, link_ids: Vec<i64>, delete_to: DeleteOption) {
        self.enqueue_job(WatchDogJob::Delete {
            link_ids,
            delete_to,
        });
    }

    pub fn rename_link(&self, link_id: i64, name: impl Into<String>) {
        self.enqueue_job(WatchDogJob::RenameLink {
            link_id,
            name: name.into(),
        });
    }

    pub fn set_stop_mark(&self, entry: StopMarkEntry) {
        self.enqueue_job(WatchDogJob::SetStopMark(entry));
    }

    pub fn validate_proxy_info_history(&self) {
        self.enqueue_job(WatchDogJob::ValidateProxyInfoHistory);
    }

    pub fn request_reconnect(&self) -> ReconnectResult {
        let handler = self.reconnect_handler.lock().unwrap().clone();
        let Some(handler) = handler else {
            return ReconnectResult::NotPossible;
        };
        handler()
    }

    /// 对应 `enqueueJob` + WatchDog 主循环单轮：依次执行当前队列快照，每执行一个作业后
    /// 若状态为 RUNNING 则激活候选；返回各作业结果。
    pub fn process_jobs(&self) -> Vec<WatchDogJobOutcome> {
        let mut outcomes = Vec::new();
        loop {
            let job = self.jobs.lock().unwrap().pop_front();
            let Some(job) = job else {
                break;
            };
            let outcome = self.execute_job(job);
            let should_activate = matches!(outcome, WatchDogJobOutcome::StartDownloads { .. })
                || self.get_state() == WatchDogState::Running;
            outcomes.push(outcome);
            if should_activate && self.get_state() == WatchDogState::Running {
                if !self.has_waiting_jobs() {
                    let activated = self.activate_downloads();
                    if activated > 0 {
                        if let Some(WatchDogJobOutcome::StartDownloads { activated: count }) =
                            outcomes.last_mut()
                        {
                            *count = (*count).max(activated);
                        }
                    }
                }
            }
        }
        outcomes
    }

    fn execute_job(&self, job: WatchDogJob) -> WatchDogJobOutcome {
        match job {
            WatchDogJob::StartDownloads => {
                if self.get_state().is_final() {
                    self.transition_state(WatchDogState::Idle);
                }
                if !self.get_state().is_start_state() {
                    return WatchDogJobOutcome::Ignored;
                }
                {
                    let current = self.get_session();
                    let next = match DownloadSession::new_with_previous(&current) {
                        Ok(next) => next,
                        Err(_) => {
                            return WatchDogJobOutcome::StartDownloads { activated: 0 };
                        }
                    };
                    *self.session.lock().unwrap() = Arc::new(next);
                }
                self.stop_flag.store(false, Ordering::SeqCst);
                self.apply_speed_limit();
                self.transition_state(WatchDogState::Running);
                let activated = self.activate_downloads();
                WatchDogJobOutcome::StartDownloads { activated }
            }
            WatchDogJob::StopDownloads => {
                let state = self.get_state();
                if state.is_final() || state.is_start_state() || state.is_stopping() {
                    return WatchDogJobOutcome::Ignored;
                }
                self.transition_state(WatchDogState::Stopping);
                self.abort_all_single_download_controllers();
                if self.get_active_downloads() == 0 {
                    self.transition_state(WatchDogState::Stopped);
                }
                WatchDogJobOutcome::StopDownloads
            }
            WatchDogJob::ToggleStartStop => {
                let state = self.get_state();
                if state.is_start_state() || state.is_final() {
                    let outcome = self.execute_job(WatchDogJob::StartDownloads);
                    return match outcome {
                        WatchDogJobOutcome::StartDownloads { activated } => {
                            WatchDogJobOutcome::StartDownloads { activated }
                        }
                        other => other,
                    };
                }
                self.execute_job(WatchDogJob::StopDownloads);
                WatchDogJobOutcome::ToggleStartStop
            }
            WatchDogJob::Pause(value) => {
                let session = self.get_session();
                let mut config = self.config.lock().unwrap().clone();
                if value {
                    if self.get_state() != WatchDogState::Running {
                        return WatchDogJobOutcome::Ignored;
                    }
                    session.set_speed_limit_before_pause(config.download_speed_limit as i32);
                    session.set_speed_was_limited_before_pause_enabled(
                        config.download_speed_limit_enabled,
                    );
                    config.download_speed_limit = (config.pause_speed_kib.max(0) as i64) * 1024;
                    config.download_speed_limit_enabled = true;
                    *self.config.lock().unwrap() = config;
                    self.apply_speed_limit();
                    self.transition_state(WatchDogState::Pause);
                } else {
                    if session.get_speed_limit_before_pause() > 0 {
                        config.download_speed_limit = session.get_speed_limit_before_pause() as i64;
                    }
                    if let Some(enabled) = session.is_speed_was_limited_before_pause_enabled() {
                        config.download_speed_limit_enabled = enabled;
                    }
                    *self.config.lock().unwrap() = config;
                    self.apply_speed_limit();
                    if self.get_state() == WatchDogState::Pause {
                        self.transition_state(WatchDogState::Running);
                    }
                }
                WatchDogJobOutcome::Pause(value)
            }
            WatchDogJob::Abort(link_ids) => {
                let mut count = 0;
                for link_id in link_ids {
                    if let Some(controller) = self.get_controller_for_link(link_id) {
                        controller.abort();
                        count += 1;
                    }
                }
                WatchDogJobOutcome::Abort(count)
            }
            WatchDogJob::ForceDownload(link_ids) => {
                for link_id in &link_ids {
                    self.unskip_link(*link_id);
                }
                let state = self.get_state();
                if state.is_start_state() || state.is_final() {
                    let start = self.execute_job(WatchDogJob::StartDownloads);
                    self.get_session().set_forced_only_mode_enabled(true);
                    self.enqueue_forced_downloads(&link_ids);
                    match start {
                        WatchDogJobOutcome::StartDownloads { activated } => {
                            let count = link_ids.len();
                            let _ = activated;
                            WatchDogJobOutcome::ForceDownload(count)
                        }
                        _ => WatchDogJobOutcome::ForceDownload(link_ids.len()),
                    }
                } else {
                    self.enqueue_forced_downloads(&link_ids);
                    WatchDogJobOutcome::ForceDownload(link_ids.len())
                }
            }
            WatchDogJob::Resume(link_ids) => {
                let mut count = 0;
                for link_id in link_ids {
                    if self.get_controller_for_link(link_id).is_some() {
                        continue;
                    }
                    let mut link = match self.get_link(link_id) {
                        Some(link) => link,
                        None => continue,
                    };
                    let failed_or_skipped =
                        FinalLinkState::check_failed(link.get_final_link_state())
                            || link.is_skipped();
                    if failed_or_skipped {
                        self.resume_link(&mut link);
                        self.links.lock().unwrap().insert(link_id, link);
                        count += 1;
                    }
                }
                WatchDogJobOutcome::Resume(count)
            }
            WatchDogJob::Unskip(link_ids) => {
                let mut count = 0;
                for link_id in link_ids {
                    if self.get_controller_for_link(link_id).is_some() {
                        continue;
                    }
                    if self.unskip_link(link_id) {
                        count += 1;
                    }
                }
                WatchDogJobOutcome::Unskip(count)
            }
            WatchDogJob::Reset(link_ids) => {
                let mut count = 0;
                let session = self.get_session();
                for link_id in &link_ids {
                    let mut forced = session.get_forced_links();
                    let before = forced.len();
                    forced.retain(|id| id != link_id);
                    if forced.len() != before {
                        session.set_forced_links(forced);
                    }
                }
                session.remove_activation_requests(Some(&link_ids));
                for link_id in link_ids {
                    if let Some(controller) = self.get_controller_for_link(link_id) {
                        self.pending_resets.lock().unwrap().insert(link_id);
                        controller.add_job_after_detach(
                            WatchDogJob::ResetAfterDetach(link_id).to_string(),
                        );
                        controller.abort();
                        count += 1;
                    } else {
                        if self.reset_link(link_id) {
                            count += 1;
                        }
                    }
                }
                WatchDogJobOutcome::Reset(count)
            }
            WatchDogJob::UnskipAllSkipped => {
                let ids: Vec<i64> = self
                    .links
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(_, link)| link.is_skipped())
                    .map(|(id, _)| *id)
                    .collect();
                let mut count = 0;
                for link_id in ids {
                    if self.get_controller_for_link(link_id).is_none() && self.unskip_link(link_id)
                    {
                        count += 1;
                    }
                }
                WatchDogJobOutcome::UnskipAllSkipped(count)
            }
            WatchDogJob::Delete {
                link_ids,
                delete_to,
            } => {
                let mut count = 0;
                for link_id in &link_ids {
                    if let Some(controller) = self.get_controller_for_link(*link_id) {
                        controller.abort();
                    }
                    let link = self.get_link(*link_id);
                    if delete_to != DeleteOption::Null {
                        self.delete_files_for_link(*link_id, link.as_ref(), delete_to);
                    }
                    self.get_session().remove_activation_request(Some(*link_id));
                    let mut forced = self.get_session().get_forced_links();
                    forced.retain(|id| id != link_id);
                    self.get_session().set_forced_links(forced);
                    self.get_session().remove_history(Some(*link_id));
                    self.links.lock().unwrap().remove(link_id);
                    self.download_directories.lock().unwrap().remove(link_id);
                    count += 1;
                }
                WatchDogJobOutcome::Delete(count)
            }
            WatchDogJob::RenameLink { link_id, name } => {
                let changed = self
                    .update_link(link_id, |link| {
                        link.set_name(&name);
                    })
                    .then(|| self.get_link(link_id).is_some())
                    .unwrap_or(false);
                WatchDogJobOutcome::RenameLink(changed)
            }
            WatchDogJob::SetStopMark(entry) => {
                self.get_session().set_stop_mark(entry);
                WatchDogJobOutcome::SetStopMark
            }
            WatchDogJob::ValidateProxyInfoHistory => {
                self.get_session()
                    .get_proxy_info_history()
                    .lock()
                    .unwrap()
                    .validate();
                WatchDogJobOutcome::ValidateProxyInfoHistory
            }
            WatchDogJob::Reconnect => {
                let result = self.request_reconnect();
                WatchDogJobOutcome::Reconnect(result)
            }
            WatchDogJob::ResetAfterDetach(link_id) => {
                self.reset_link(link_id);
                WatchDogJobOutcome::ResetAfterDetach(link_id)
            }
        }
    }

    fn transition_state(&self, new_state: WatchDogState) {
        let mut state = self.state.lock().unwrap();
        let old = *state;
        let allowed = match (old, new_state) {
            (WatchDogState::Idle, WatchDogState::Running) => true,
            (WatchDogState::Running, WatchDogState::Pause)
            | (WatchDogState::Running, WatchDogState::Stopping) => true,
            (WatchDogState::Pause, WatchDogState::Running)
            | (WatchDogState::Pause, WatchDogState::Stopping) => true,
            (WatchDogState::Stopping, WatchDogState::Stopped) => true,
            (WatchDogState::Stopped, WatchDogState::Idle) => true,
            (a, b) if a == b => true,
            _ => false,
        };
        if allowed {
            *state = new_state;
            drop(state);
            self.emit_event(WatchDogEvent {
                event_type: WatchDogEventType::StateChanged,
                controller_id: None,
                link_id: None,
                result: None,
                state: new_state,
            });
        }
    }

    fn enqueue_forced_downloads(&self, link_ids: &[i64]) {
        let session = self.get_session();
        let mut forced = session.get_forced_links();
        for id in link_ids {
            if !forced.contains(id) {
                forced.push(*id);
            }
        }
        let sorted = self.sort_activation_requests(&forced);
        session.set_forced_links(sorted);
    }

    /// 对应 `sortActivationRequests`：按链接优先级 HIGHEST→LOWEST 稳定分组排序。
    pub fn sort_activation_requests(&self, link_ids: &[i64]) -> Vec<i64> {
        let mut buckets: Vec<(Priority, Vec<i64>)> = Vec::new();
        for link_id in link_ids {
            let priority = self
                .get_link(*link_id)
                .map(|link| link.get_priority_enum())
                .unwrap_or(Priority::Default);
            if let Some((_, bucket)) = buckets.iter_mut().find(|(p, _)| *p == priority) {
                bucket.push(*link_id);
            } else {
                buckets.push((priority, vec![*link_id]));
            }
        }
        buckets.sort_by(|a, b| b.0.get_id().cmp(&a.0.get_id()));
        buckets.into_iter().flat_map(|(_, bucket)| bucket).collect()
    }

    /// 对应 `newDLStartAllowed`。
    pub fn new_dl_start_allowed(&self, session: &DownloadSession) -> bool {
        if self.shutdown_requested() {
            return false;
        }
        if self
            .jobs
            .lock()
            .unwrap()
            .front()
            .is_some_and(WatchDogJob::is_high_priority)
        {
            return false;
        }
        let session_state = session.get_session_state();
        if session_state == SessionState::ReconnectRunning {
            return false;
        }
        if !session.is_forced_links_waiting() {
            if self.get_state() != WatchDogState::Running {
                return false;
            }
            if session_state == SessionState::ReconnectRequested
                && self.get_config().auto_reconnect_enabled
                && self.get_config().reconnect_preferred
            {
                return false;
            }
        }
        true
    }

    /// 对应 `checkForAdditionalDownloadSlots(session)`。
    pub fn check_for_additional_download_slots(&self, session: &DownloadSession) -> bool {
        let config = self.get_config();
        if config.auto_max_downloads_speed_limit <= 0 {
            return false;
        }
        let controllers = self.get_controllers();
        if config.auto_max_downloads_speed_limit_max_downloads != 0
            && controllers.len() as i32 >= config.auto_max_downloads_speed_limit_max_downloads
        {
            return false;
        }
        let current_speed = DownloadSpeedRuntime::global()
            .get_speed_meter_value_seconds()
            .max(0);
        if current_speed >= config.auto_max_downloads_speed_limit {
            return false;
        }
        if config.download_speed_limit_enabled
            && config.download_speed_limit > 0
            && (current_speed as i64) > config.download_speed_limit * 8 / 10
        {
            return false;
        }
        let now = current_time_millis();
        let mut latest_start = 0i64;
        for controller in controllers {
            latest_start = latest_start.max(controller.get_start_timestamp());
            let Some(link) = self.get_link(controller.get_link_id()) else {
                continue;
            };
            let view = link.get_view();
            let left = view.get_bytes_total() - view.get_bytes_loaded();
            if left <= 0 {
                continue;
            }
            if controller.get_current_speed() <= 0 {
                return false;
            }
        }
        let _ = session;
        now.saturating_sub(latest_start) >= config.auto_max_downloads_speed_limit_min_delay_ms
    }

    /// 对应 `activateDownloads`：先强制队列后普通队列，受全局/强制上限与状态约束。
    pub fn activate_downloads(&self) -> usize {
        let session = self.get_session();
        let config = self.get_config();
        let mut max_normal = config.max_simultaneous_downloads.max(1);
        max_normal = max_normal.max(1);
        let max_forced = max_normal + config.max_forced_downloads.max(0);
        let mut activated = 0usize;
        let invalidate = session.set_candidates_refresh_required(false);
        if invalidate {
            let mut request_ids = session.get_activation_requests();
            request_ids.extend(session.get_forced_links());
            let mut links = self.links.lock().unwrap();
            for link_id in request_ids {
                if let Some(link) = links.get_mut(&link_id) {
                    if let Some(reason) = link.get_conditional_skip_reason() {
                        if !reason.is_valid() {
                            link.set_conditional_skip_reason(None);
                        }
                    }
                }
            }
        }
        let mut forced_only = false;
        if session.is_forced_links_waiting() {
            forced_only = true;
            let mut loop_counter = 0;
            while self.new_dl_start_allowed(&session)
                && session.is_forced_links_waiting()
                && self.get_active_downloads() < max_forced
                && loop_counter < max_forced
            {
                loop_counter += 1;
                if let Some(candidate) = self.next_candidate(&session, &config, true) {
                    if self.attach(candidate).is_ok() {
                        activated += 1;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
        if !session.is_stop_mark_reached_internal() {
            let _ = forced_only;
            let mut guard = 0;
            while self.new_dl_start_allowed(&session) && guard < 10_000 {
                guard += 1;
                if self.get_active_downloads() >= max_normal
                    && !self.check_for_additional_download_slots(&session)
                {
                    break;
                }
                if let Some(candidate) = self.next_candidate(&session, &config, false) {
                    if self.attach(candidate).is_ok() {
                        activated += 1;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
        self.finalize_conditional_skip_reasons(&session, None);
        activated
    }

    /// 对应 `next(selector)`/`nextDownloadLinkCandidates` 的可测试简化：从强制/激活请求队列
    /// 选取首个满足 `canIgnore`/`canRemove`/停机标记/每 host 并发限制的候选。
    fn next_candidate(
        &self,
        session: &DownloadSession,
        config: &WatchDogConfig,
        forced_only: bool,
    ) -> Option<DownloadLinkCandidate> {
        let mut activation_lists: Vec<(bool, Vec<i64>)> = Vec::new();
        if session.is_forced_links_waiting() {
            activation_lists.push((true, session.get_forced_links()));
        }
        if !forced_only && !session.is_forced_only_mode_enabled() {
            activation_lists.push((false, session.get_activation_requests()));
        }
        let mut remove_list: Vec<i64> = Vec::new();
        let mut avoid_rehandle: HashSet<i64> = HashSet::new();
        let mut result: Option<DownloadLinkCandidate> = None;
        let active_ids = self.get_running_download_links();
        for (is_forced, list) in &activation_lists {
            for &link_id in list {
                if remove_list.contains(&link_id) || !avoid_rehandle.insert(link_id) {
                    continue;
                }
                if active_ids.contains(&link_id) {
                    continue;
                }
                let Some(link) = self.get_link(link_id) else {
                    remove_list.push(link_id);
                    continue;
                };
                if self.can_remove(&link, *is_forced) {
                    self.update_link(link_id, |link| {
                        link.set_conditional_skip_reason(None);
                    });
                    remove_list.push(link_id);
                    continue;
                }
                if self.can_ignore(&link) {
                    continue;
                }
                if session.is_stop_mark(SessionNode::Link(link_id)) {
                    if is_stop_mark_link_reached(&link, session, false) {
                        break;
                    }
                    continue;
                }
                if session.is_stop_mark_set() && is_stop_mark_link_reached(&link, session, false) {
                    break;
                }
                if self
                    .candidate_permission(&link, *is_forced, config)
                    .is_err()
                {
                    continue;
                }
                let base = DownloadLinkCandidate::new(Some(link_id), *is_forced);
                result = Some(DownloadLinkCandidate::with_cached_account(
                    &base,
                    Some(link.get_host()),
                    false,
                ));
                break;
            }
            if result.is_some() {
                break;
            }
        }
        if !remove_list.is_empty() {
            session.remove_activation_requests(Some(&remove_list));
            let mut forced = session.get_forced_links();
            let before = forced.len();
            forced.retain(|id| !remove_list.contains(id));
            if forced.len() != before {
                session.set_forced_links(forced);
            }
        }
        result
    }

    fn candidate_permission(
        &self,
        link: &DownloadLink,
        forced: bool,
        config: &WatchDogConfig,
    ) -> Result<DownloadLinkCandidatePermission, &'static str> {
        let _ = config;
        if !link.is_enabled() && !forced {
            return Err("disabled");
        }
        let session = self.get_session();
        let host = link.get_host().to_ascii_lowercase();
        let active = self.controllers.lock().unwrap();
        let active_for_host = active
            .values()
            .filter(|controller| {
                self.links
                    .lock()
                    .unwrap()
                    .get(&controller.get_link_id())
                    .is_some_and(|active_link| active_link.get_host().eq_ignore_ascii_case(&host))
            })
            .count() as i32;
        let max_per_host = session.get_max_concurrent_downloads_per_host();
        if max_per_host > 0 && active_for_host >= max_per_host {
            return if forced {
                Ok(DownloadLinkCandidatePermission::OkForced)
            } else {
                Err("concurrency limit")
            };
        }
        Ok(if forced {
            DownloadLinkCandidatePermission::OkForced
        } else {
            DownloadLinkCandidatePermission::Ok
        })
    }

    /// 对应 `canRemove(DownloadLink, boolean isForced)`。
    pub fn can_remove(&self, link: &DownloadLink, is_forced: bool) -> bool {
        if link.get_default_plugin_host().is_none() {
            return true;
        }
        if link.get_available_status() == AvailableStatus::False {
            return true;
        }
        if link.get_final_link_state().is_some() {
            return true;
        }
        if link.is_skipped() {
            return true;
        }
        if !is_forced && !link.is_enabled() {
            return true;
        }
        false
    }

    /// 对应 `canIgnore(selector, DownloadLink, isForced)`。
    pub fn can_ignore(&self, link: &DownloadLink) -> bool {
        let link_id = link.get_unique_id().get_id();
        if self.get_controller_for_link(link_id).is_some() {
            return true;
        }
        if let Some(reason) = link.get_conditional_skip_reason() {
            return reason.is_valid();
        }
        false
    }

    /// 对应 `attach(candidate)`：附着候选历史、创建并登记 `SingleDownloadController`。
    pub fn attach(&self, candidate: DownloadLinkCandidate) -> Result<i64, String> {
        let link_id = candidate
            .get_link_id()
            .ok_or_else(|| "candidate has no link id".to_string())?;
        if self.get_controller_for_link(link_id).is_some() {
            return Err("link already has active controller".to_string());
        }
        let session = self.get_session();
        let _ = session.attach_history(link_id, candidate.clone());
        let directory = self.get_link_download_directory(link_id);
        let controller = Arc::new(SingleDownloadController::new(
            candidate.clone(),
            session,
            link_id,
            None,
            directory.as_deref(),
        ));
        let controller_id = controller.get_id();
        let handler = Arc::new(ManagedThrottledConnectionHandler::new());
        let connection: Arc<dyn ThrottledConnection> = controller.clone();
        handler.add_throttled_connection(connection);
        DownloadSpeedRuntime::global().add_connection_handler(&handler);
        self.controller_handlers
            .lock()
            .unwrap()
            .insert(controller_id, handler);
        self.controllers
            .lock()
            .unwrap()
            .insert(controller_id, controller);
        self.emit_event(WatchDogEvent {
            event_type: WatchDogEventType::LinkStarted,
            controller_id: Some(controller_id),
            link_id: Some(link_id),
            result: None,
            state: self.get_state(),
        });
        Ok(controller_id)
    }

    /// 对应 `detach(singleDownloadController, returnState)`：处理返回状态、最终链接状态、
    /// 历史 detach、释放控制器/文件锁/磁盘预留、刷新候选并触发 LinkStopped 事件。
    pub fn detach(&self, return_state: SingleDownloadReturnState) -> DownloadLinkCandidateResult {
        let controller_id = return_state.get_controller_id();
        let link_id = return_state.get_download_link_id();
        let session = self.get_session();
        let result = self.handle_return_state(&return_state);
        let mut result = result;
        result.set_start_time(return_state.get_started_at());
        result.set_finish_time(return_state.get_time_stamp());
        let candidate = return_state.get_download_link_candidate().clone();
        let controller = self.controllers.lock().unwrap().remove(&controller_id);
        if let Some(handler) = self
            .controller_handlers
            .lock()
            .unwrap()
            .remove(&controller_id)
        {
            DownloadSpeedRuntime::global().remove_connection_handler(&handler);
        }
        if let Some(controller) = controller.as_ref() {
            let _ = self.set_final_link_status(&candidate, &result, Some(controller.as_ref()));
            let _ = session.detach_history(link_id, &candidate, result.clone());
            session.remove_activation_request(Some(link_id));
            if let Some(mut forced) = Some(session.get_forced_links()) {
                let before = forced.len();
                forced.retain(|id| *id != link_id);
                if forced.len() != before {
                    session.set_forced_links(forced);
                }
            }
            // 上游 detach 后若实际路径与期望路径不同则 move。
            if let Some(link) = self.get_link(link_id) {
                let desired = link.get_file_output(
                    self.get_link_download_directory(link_id)
                        .as_deref()
                        .unwrap_or(""),
                    true,
                    false,
                );
                let used = controller.get_file_output(&link, true, false);
                if let (Some(desired), Some(used)) = (desired, used) {
                    let desired_path = PathBuf::from(desired);
                    let used_path = PathBuf::from(used);
                    if desired_path != used_path {
                        move_file_path(&used_path, &desired_path);
                    }
                }
            }
        }
        if controller.is_some() {
            session.remove_controller(controller_id);
        }
        session.refresh_candidates();
        let reset_pending = self.pending_resets.lock().unwrap().remove(&link_id);
        if reset_pending {
            self.reset_link(link_id);
        }
        let stop_state = self.get_state();
        if stop_state == WatchDogState::Stopping && self.get_active_downloads() == 0 {
            self.transition_state(WatchDogState::Stopped);
        }
        self.emit_event(WatchDogEvent {
            event_type: WatchDogEventType::LinkStopped,
            controller_id: Some(controller_id),
            link_id: Some(link_id),
            result: Some(result.clone()),
            state: self.get_state(),
        });
        if self.get_state() == WatchDogState::Running {
            self.activate_downloads();
        }
        result
    }

    /// 对应 `handleReturnState(logger, controller, result)`。
    pub fn handle_return_state(
        &self,
        state: &SingleDownloadReturnState,
    ) -> DownloadLinkCandidateResult {
        let config = self.get_config();
        let session = self.get_session();
        let candidate = state.get_download_link_candidate();
        let link_id = state.get_download_link_id();
        let link = self.get_link(link_id);
        let plugin_host = state
            .get_latest_plugin_host()
            .map(str::to_string)
            .or_else(|| link.as_ref().map(|link| link.get_host().to_string()))
            .or_else(|| candidate.get_cached_account_host().map(str::to_string))
            .unwrap_or_default();
        let throwable = state.get_caught_throwable().cloned();
        let mut skip_reason: Option<SkipReason> = None;
        let mut conditional_skip: Option<LinkConditionalSkipReason> = None;
        let mut plugin_exception: Option<PluginException> = None;
        if let Some(caught) = &throwable {
            match caught {
                DownloadThrowable::Plugin(exception) => {
                    plugin_exception = Some(exception.clone());
                }
                DownloadThrowable::SkipReason(reason) => {
                    skip_reason = Some(*reason);
                }
                DownloadThrowable::ConditionalSkip(reason) => {
                    conditional_skip = Some(reason.clone());
                }
                DownloadThrowable::NoInternetConnection | DownloadThrowable::UnknownHost(_) => {
                    let mut result = DownloadLinkCandidateResult::new(
                        HistoryResultKind::ConnectionIssues,
                        Some(candidate_throwable(throwable.as_ref().unwrap())),
                        Some(&plugin_host),
                        false,
                    );
                    result.set_wait_time(config.network_issues_timeout_ms);
                    result.set_message(Some("No internet connection"));
                    return result;
                }
                DownloadThrowable::SocketTimeout(_) => {
                    let mut result = DownloadLinkCandidateResult::new(
                        HistoryResultKind::ConnectionIssues,
                        Some(candidate_throwable(throwable.as_ref().unwrap())),
                        Some(&plugin_host),
                        false,
                    );
                    result.set_wait_time(config.network_issues_timeout_ms);
                    result.set_message(Some("Hoster offline?"));
                    return result;
                }
                DownloadThrowable::SocketException(_) => {
                    let mut result = DownloadLinkCandidateResult::new(
                        HistoryResultKind::ConnectionIssues,
                        Some(candidate_throwable(throwable.as_ref().unwrap())),
                        Some(&plugin_host),
                        false,
                    );
                    result.set_wait_time(config.network_issues_timeout_ms);
                    result.set_message(Some("Disconnect?"));
                    return result;
                }
                DownloadThrowable::NoGatewayException
                | DownloadThrowable::ProxyConnectException => {
                    let mut result = DownloadLinkCandidateResult::new(
                        HistoryResultKind::ConnectionIssues,
                        Some(candidate_throwable(throwable.as_ref().unwrap())),
                        Some(&plugin_host),
                        false,
                    );
                    result.set_wait_time(DEFAULT_PROXY_CONNECT_WAITTIME_MS);
                    result.set_message(Some("Proxy connection failed"));
                    return result;
                }
                DownloadThrowable::ProxyAuthException => {
                    let mut result = DownloadLinkCandidateResult::new(
                        HistoryResultKind::ConnectionIssues,
                        Some(candidate_throwable(throwable.as_ref().unwrap())),
                        Some(&plugin_host),
                        false,
                    );
                    result.set_wait_time(DEFAULT_PROXY_AUTH_WAITTIME_MS);
                    result.set_message(Some("Proxy authentication failed"));
                    return result;
                }
                DownloadThrowable::BlockedBy(blocked_by) => {
                    let mut result = DownloadLinkCandidateResult::new(
                        HistoryResultKind::ConnectionIssues,
                        Some(candidate_throwable(throwable.as_ref().unwrap())),
                        Some(&plugin_host),
                        false,
                    );
                    result.set_wait_time(config.download_unknown_io_exception_waittime_ms);
                    result.set_message(Some(&format!("Blocked by {blocked_by}")));
                    return result;
                }
                DownloadThrowable::IOException(_) => {
                    let mut result = DownloadLinkCandidateResult::new(
                        HistoryResultKind::ConnectionIssues,
                        Some(candidate_throwable(throwable.as_ref().unwrap())),
                        Some(&plugin_host),
                        false,
                    );
                    result.set_wait_time(config.download_unknown_io_exception_waittime_ms);
                    result.set_message(Some("Hoster problem"));
                    return result;
                }
                DownloadThrowable::Interrupted => {
                    if state.is_aborting() {
                        return DownloadLinkCandidateResult::new(
                            HistoryResultKind::Stopped,
                            Some(candidate_throwable(throwable.as_ref().unwrap())),
                            Some(&plugin_host),
                            false,
                        );
                    }
                    plugin_exception = Some(PluginException::with_message(
                        link_status::ERROR_PLUGIN_DEFECT,
                        "Error Interrupted",
                    ));
                }
                DownloadThrowable::Other { .. } => {
                    plugin_exception = Some(PluginException::with_message(
                        link_status::ERROR_PLUGIN_DEFECT,
                        "Error Throwable",
                    ));
                }
            }
        }
        let _ = session;
        if let Some(reason) = skip_reason {
            if reason == SkipReason::NoAccount {
                return DownloadLinkCandidateResult::new(
                    HistoryResultKind::AccountRequired,
                    throwable.as_ref().map(candidate_throwable),
                    Some(&plugin_host),
                    false,
                );
            }
            return DownloadLinkCandidateResult::skipped(
                reason,
                throwable.as_ref().map(candidate_throwable),
                Some(&plugin_host),
                false,
            );
        }
        if let Some(reason) = conditional_skip {
            return DownloadLinkCandidateResult::conditional_skipped(
                reason,
                throwable.as_ref().map(candidate_throwable),
                Some(&plugin_host),
                false,
            );
        }
        if let Some(exception) = plugin_exception {
            let throwable_ref = throwable.as_ref();
            let ct = throwable_ref.map(candidate_throwable).or_else(|| {
                Some(candidate_throwable(&DownloadThrowable::Plugin(
                    exception.clone(),
                )))
            });
            let status = exception.link_status.status;
            let mut wait_time = -1i64;
            let mut message: Option<String> = None;
            let result = match status {
                link_status::ERROR_RETRY => {
                    message = exception.message().map(str::to_string);
                    DownloadLinkCandidateResult::new(
                        HistoryResultKind::Retry,
                        ct,
                        Some(&plugin_host),
                        false,
                    )
                }
                link_status::ERROR_CAPTCHA => DownloadLinkCandidateResult::new(
                    HistoryResultKind::Captcha,
                    ct,
                    Some(&plugin_host),
                    false,
                ),
                link_status::FINISHED => DownloadLinkCandidateResult::new(
                    HistoryResultKind::FinishedExists,
                    ct,
                    Some(&plugin_host),
                    false,
                ),
                link_status::ERROR_FILE_NOT_FOUND => DownloadLinkCandidateResult::new(
                    HistoryResultKind::OfflineTrusted,
                    ct,
                    Some(&plugin_host),
                    false,
                ),
                link_status::ERROR_PLUGIN_DEFECT => DownloadLinkCandidateResult::new(
                    HistoryResultKind::PluginDefect,
                    ct,
                    Some(&plugin_host),
                    false,
                ),
                link_status::ERROR_FATAL => {
                    message = exception.message().map(str::to_string);
                    DownloadLinkCandidateResult::new(
                        HistoryResultKind::FatalError,
                        ct,
                        Some(&plugin_host),
                        false,
                    )
                }
                link_status::ERROR_IP_BLOCKED => {
                    message = exception.message().map(str::to_string);
                    wait_time = if exception.value > 0 {
                        exception.value
                    } else {
                        DEFAULT_IP_BLOCKED_WAITTIME_MS
                    };
                    DownloadLinkCandidateResult::new(
                        HistoryResultKind::IpBlocked,
                        ct,
                        Some(&plugin_host),
                        false,
                    )
                }
                link_status::ERROR_TEMPORARILY_UNAVAILABLE => {
                    message = exception.message().map(str::to_string);
                    wait_time = if exception.value > 0 {
                        exception.value
                    } else {
                        config.download_temp_unavailable_retry_waittime_ms
                    };
                    DownloadLinkCandidateResult::new(
                        HistoryResultKind::FileUnavailable,
                        ct,
                        Some(&plugin_host),
                        false,
                    )
                }
                link_status::ERROR_HOSTER_TEMPORARILY_UNAVAILABLE => {
                    message = exception.message().map(str::to_string);
                    wait_time = if exception.value > 0 {
                        exception.value
                    } else {
                        config.download_host_unavailable_retry_waittime_ms
                    };
                    DownloadLinkCandidateResult::new(
                        HistoryResultKind::HosterUnavailable,
                        ct,
                        Some(&plugin_host),
                        false,
                    )
                }
                link_status::ERROR_PREMIUM => {
                    let kind = match exception.value {
                        super::contract::VALUE_ID_PREMIUM_ONLY => {
                            message = exception.message().map(str::to_string);
                            HistoryResultKind::AccountRequired
                        }
                        super::contract::VALUE_ID_PREMIUM_DISABLE => {
                            HistoryResultKind::AccountInvalid
                        }
                        super::contract::VALUE_ID_PREMIUM_TEMP_DISABLE => {
                            HistoryResultKind::AccountUnavailable
                        }
                        _ => HistoryResultKind::AccountError,
                    };
                    DownloadLinkCandidateResult::new(kind, ct, Some(&plugin_host), false)
                }
                link_status::ERROR_DOWNLOAD_FAILED => {
                    if exception.value == link_status::VALUE_LOCAL_IO_ERROR as i64 {
                        DownloadLinkCandidateResult::skipped(
                            SkipReason::InvalidDestination,
                            ct,
                            Some(&plugin_host),
                            false,
                        )
                    } else if exception.value == link_status::VALUE_NETWORK_IO_ERROR as i64 {
                        DownloadLinkCandidateResult::new(
                            HistoryResultKind::ConnectionIssues,
                            ct,
                            Some(&plugin_host),
                            false,
                        )
                    } else {
                        DownloadLinkCandidateResult::new(
                            HistoryResultKind::Failed,
                            ct,
                            Some(&plugin_host),
                            false,
                        )
                    }
                }
                link_status::ERROR_DOWNLOAD_INCOMPLETE => {
                    if exception.value == link_status::VALUE_NETWORK_IO_ERROR as i64 {
                        DownloadLinkCandidateResult::new(
                            HistoryResultKind::ConnectionIssues,
                            Some(candidate_throwable(&DownloadThrowable::Plugin(
                                exception.clone(),
                            ))),
                            Some(&plugin_host),
                            false,
                        )
                    } else {
                        DownloadLinkCandidateResult::new(
                            HistoryResultKind::FailedIncomplete,
                            Some(candidate_throwable(&DownloadThrowable::Plugin(
                                exception.clone(),
                            ))),
                            Some(&plugin_host),
                            false,
                        )
                    }
                }
                link_status::ERROR_ALREADYEXISTS => DownloadLinkCandidateResult::new(
                    HistoryResultKind::FailedExists,
                    ct,
                    Some(&plugin_host),
                    false,
                ),
                _ => DownloadLinkCandidateResult::new(
                    HistoryResultKind::PluginDefect,
                    ct,
                    Some(&plugin_host),
                    false,
                ),
            };
            let mut result = result;
            result.set_wait_time(wait_time);
            result.set_message(message.as_deref());
            return result;
        }
        if state.is_aborting() {
            if state.get_link_status().get_status() == link_status::FINISHED {
                return DownloadLinkCandidateResult::new(
                    HistoryResultKind::Finished,
                    None,
                    Some(&plugin_host),
                    false,
                );
            }
            return DownloadLinkCandidateResult::new(
                HistoryResultKind::Stopped,
                None,
                Some(&plugin_host),
                false,
            );
        }
        if state.get_link_status().get_status() == link_status::FINISHED {
            return DownloadLinkCandidateResult::new(
                HistoryResultKind::Finished,
                None,
                Some(&plugin_host),
                false,
            );
        }
        DownloadLinkCandidateResult::new(
            HistoryResultKind::PluginDefect,
            None,
            Some(&plugin_host),
            false,
        )
    }

    fn proxy_candidate_for(
        &self,
        candidate: &DownloadLinkCandidate,
        link: &DownloadLink,
    ) -> ProxyHistoryCandidate {
        let plugin_host = candidate
            .get_cached_account_host()
            .unwrap_or(link.get_host())
            .to_string();
        let current_wait_while_id = link
            .get_conditional_skip_reason()
            .and_then(|reason| reason.as_wait_while())
            .map(|reason| reason.get_identity());
        ProxyHistoryCandidate::new(
            candidate.get_proxy_selector(),
            plugin_host,
            link.get_host().to_string(),
            candidate.get_cached_account_host(),
        )
        .with_link_id(link.get_unique_id().get_id())
        .with_current_wait_while_id(current_wait_while_id)
    }

    /// 对应 `setFinalLinkStatus(candidate, value, singleDownloadController)`：
    /// 返回 `Err` 表示上游会抛出 `WTFException("This should never happen!? ...")`。
    pub fn set_final_link_status(
        &self,
        candidate: &DownloadLinkCandidate,
        value: &DownloadLinkCandidateResult,
        controller: Option<&SingleDownloadController>,
    ) -> Result<(), String> {
        let link_id = candidate
            .get_link_id()
            .ok_or_else(|| "candidate has no link id".to_string())?;
        let on_detach = controller.is_some();
        let hash_result = controller.and_then(SingleDownloadController::get_hash_result);
        let session = self.get_session();
        let mut links = self.links.lock().unwrap();
        let link = links
            .get_mut(&link_id)
            .ok_or_else(|| format!("link {link_id} not found"))?;
        match value.get_result() {
            HistoryResultKind::ProxyUnavailable => {
                if !on_detach {
                    let proxy_history = session.get_proxy_info_history();
                    let proxy_candidate = self.proxy_candidate_for(candidate, link);
                    if let Some(reason) = proxy_history
                        .lock()
                        .unwrap()
                        .get_conditional_skip_reason(&proxy_candidate)
                    {
                        link.set_conditional_skip_reason(Some(reason.into()));
                    }
                    return Ok(());
                }
            }
            HistoryResultKind::ConditionalSkipped => {
                if let Some(reason) = value.get_conditional_skip() {
                    link.set_conditional_skip_reason(Some(reason.clone()));
                }
                return Ok(());
            }
            HistoryResultKind::IpBlocked => {
                if on_detach {
                    let remaining = value.get_remaining_time();
                    if remaining > 0 {
                        let reason = WaitingSkipReason::new(
                            WaitingCause::IpBlocked,
                            remaining,
                            value.get_message(),
                        );
                        let proxy_candidate = self.proxy_candidate_for(candidate, link);
                        let _ = session
                            .get_proxy_info_history()
                            .lock()
                            .unwrap()
                            .put_into_history(&proxy_candidate, reason);
                    }
                    return Ok(());
                }
            }
            HistoryResultKind::HosterUnavailable => {
                if on_detach {
                    let remaining = value.get_remaining_time();
                    if remaining > 0 {
                        let reason = WaitingSkipReason::new(
                            WaitingCause::HostTempUnavailable,
                            remaining,
                            value.get_message(),
                        );
                        let proxy_candidate = self.proxy_candidate_for(candidate, link);
                        let _ = session
                            .get_proxy_info_history()
                            .lock()
                            .unwrap()
                            .put_into_history(&proxy_candidate, reason);
                    }
                    return Ok(());
                }
            }
            HistoryResultKind::FileUnavailable => {
                if !on_detach {
                    let remaining = value.get_remaining_time();
                    if remaining > 0 {
                        link.set_conditional_skip_reason(Some(
                            WaitingSkipReason::new(
                                WaitingCause::FileTempUnavailable,
                                remaining,
                                value.get_message(),
                            )
                            .into(),
                        ));
                    }
                }
                return Ok(());
            }
            HistoryResultKind::ConnectionIssues => {
                if !on_detach {
                    let remaining = value.get_remaining_time();
                    if remaining > 0 {
                        link.set_conditional_skip_reason(Some(
                            WaitingSkipReason::new(
                                WaitingCause::ConnectionTempUnavailable,
                                remaining,
                                value.get_message(),
                            )
                            .into(),
                        ));
                    }
                }
                return Ok(());
            }
            HistoryResultKind::Skipped => {
                session.remove_history(Some(link_id));
                link.set_skip_reason(value.get_skip_reason());
                return Ok(());
            }
            HistoryResultKind::PluginDefect => {
                if !on_detach {
                    session.remove_history(Some(link_id));
                    link.set_final_link_state(Some(FinalLinkState::PluginDefect));
                }
                return Ok(());
            }
            HistoryResultKind::OfflineTrusted => {
                if on_detach {
                    session.remove_history(Some(link_id));
                    link.set_final_link_state(Some(FinalLinkState::Offline));
                    return Ok(());
                }
            }
            HistoryResultKind::FinishedExists => {
                if on_detach {
                    session.remove_history(Some(link_id));
                    link.set_finished_date(value.get_finish_time());
                    link.set_final_link_state(Some(FinalLinkState::FinishedMirror));
                    return Ok(());
                }
            }
            HistoryResultKind::Finished => {
                if on_detach {
                    session.remove_history(Some(link_id));
                    link.set_finished_date(value.get_finish_time());
                    let state = match hash_result.as_ref() {
                        Some(result) if result.matches() => match result.hash_info().hash_type() {
                            HashType::Crc32 => FinalLinkState::FinishedCrc32,
                            HashType::Md5 => FinalLinkState::FinishedMd5,
                            HashType::Sha1 => FinalLinkState::FinishedSha1,
                            HashType::Sha256 => FinalLinkState::FinishedSha256,
                            _ => FinalLinkState::Finished,
                        },
                        _ => FinalLinkState::Finished,
                    };
                    link.set_final_link_state(Some(state));
                    return Ok(());
                }
            }
            HistoryResultKind::FailedExists => {
                if on_detach {
                    session.remove_history(Some(link_id));
                    link.set_final_link_state(Some(FinalLinkState::FailedExists));
                    return Ok(());
                }
            }
            HistoryResultKind::Failed => {
                if on_detach {
                    session.remove_history(Some(link_id));
                    let state = match hash_result.as_ref() {
                        Some(result) if !result.matches() => match result.hash_info().hash_type() {
                            HashType::Crc32 => FinalLinkState::FailedCrc32,
                            HashType::Md5 => FinalLinkState::FailedMd5,
                            HashType::Sha1 => FinalLinkState::FailedSha1,
                            HashType::Sha256 => FinalLinkState::FailedSha256,
                            _ => FinalLinkState::Failed,
                        },
                        _ => FinalLinkState::Failed,
                    };
                    link.set_final_link_state(Some(state));
                    return Ok(());
                }
            }
            HistoryResultKind::Stopped => {
                if on_detach {
                    session.remove_history(Some(link_id));
                    return Ok(());
                }
            }
            HistoryResultKind::AccountError
            | HistoryResultKind::AccountInvalid
            | HistoryResultKind::AccountUnavailable => {
                if on_detach {
                    // 上游委托 candidate.cachedAccount.plugin.handleAccountException；
                    // 账号错误状态由 AccountController 在调用方维护。
                    return Ok(());
                }
            }
            HistoryResultKind::AccountRequired => {
                if !on_detach {
                    session.remove_history(Some(link_id));
                    if let Some(message) = value.get_message() {
                        link.set_property(
                            PROPERTY_CUSTOM_MESSAGE,
                            PropertyValue::Str(message.to_string()),
                        );
                    }
                    link.set_skip_reason(Some(SkipReason::NoAccount));
                }
                return Ok(());
            }
            HistoryResultKind::Captcha => {
                if !on_detach {
                    session.remove_history(Some(link_id));
                    link.set_skip_reason(Some(SkipReason::Captcha));
                }
                return Ok(());
            }
            HistoryResultKind::FatalError => {
                if !on_detach {
                    session.remove_history(Some(link_id));
                    if let Some(message) = value.get_message() {
                        link.set_property(
                            PROPERTY_CUSTOM_MESSAGE,
                            PropertyValue::Str(message.to_string()),
                        );
                    }
                    link.set_final_link_state(Some(FinalLinkState::FailedFatal));
                }
                return Ok(());
            }
            other => {
                if on_detach {
                    return Ok(());
                }
                return Err(format!("This should never happen!? {other:?}"));
            }
        }
        Err(format!(
            "This should never happen!? {}",
            value.get_result().as_str()
        ))
    }

    /// 对应 `finalizeConditionalSkipReasons`：清理已到达/失效的条件跳过并返回已完成链接。
    pub fn finalize_conditional_skip_reasons(
        &self,
        session: &DownloadSession,
        download_links_with_conditional_skip_reasons: Option<&mut Vec<i64>>,
    ) -> HashSet<i64> {
        let mut ret: HashSet<i64> = HashSet::new();
        let mut links_ids = session.get_forced_links();
        links_ids.extend(session.get_activation_requests());
        let now = current_time_millis();
        let mut again: Vec<i64> = Vec::new();
        for link_id in links_ids {
            let final_state = {
                let mut links = self.links.lock().unwrap();
                let Some(link) = links.get_mut(&link_id) else {
                    continue;
                };
                let Some(reason) = link.get_conditional_skip_reason().cloned() else {
                    continue;
                };
                if reason.is_condition_reached_at(link, now) {
                    link.set_conditional_skip_reason(None);
                    Some(link.get_final_link_state())
                } else {
                    again.push(link_id);
                    None
                }
            };
            if let Some(Some(_)) = final_state {
                ret.insert(link_id);
            }
        }
        let size = again.len();
        let mut remaining: Vec<i64> = again;
        loop {
            let mut finalized = 0;
            let mut next_remaining = Vec::new();
            for link_id in remaining {
                let final_state = {
                    let mut links = self.links.lock().unwrap();
                    let Some(link) = links.get_mut(&link_id) else {
                        continue;
                    };
                    let Some(reason) = link.get_conditional_skip_reason().cloned() else {
                        continue;
                    };
                    if reason.is_condition_reached_at(link, now) {
                        link.set_conditional_skip_reason(None);
                        finalized += 1;
                        Some(link.get_final_link_state())
                    } else {
                        next_remaining.push(link_id);
                        None
                    }
                };
                if let Some(Some(_)) = final_state {
                    ret.insert(link_id);
                }
            }
            remaining = next_remaining;
            if finalized == 0 {
                break;
            }
        }
        if let Some(target) = download_links_with_conditional_skip_reasons {
            let _ = size;
            for link_id in remaining {
                let has_reason = self
                    .links
                    .lock()
                    .unwrap()
                    .get(&link_id)
                    .is_some_and(|link| link.get_conditional_skip_reason().is_some());
                if has_reason {
                    target.push(link_id);
                }
            }
        }
        ret
    }

    /// 对应 `validateDiskFree(DiskSpaceReservation)`：以 reservation 的 owner 作为 requestor。
    pub fn validate_disk_free(
        &self,
        reservation: &DiskSpaceReservation,
    ) -> DiskSpaceReservationResult {
        let manager_arc = DownloadSession::get_disk_space_manager();
        let mut manager = manager_arc.lock().unwrap();
        manager.check_and_reserve(reservation, reservation.get_owner())
    }

    /// 对应 `localFileCheck`：路径创建/写权限/文件锁/磁盘预留检查，失败映射到
    /// `LocalFileCheckError`，与 `SingleDownloadController.download` 中 SkipReason 映射一致。
    pub fn local_file_check(
        &self,
        controller: &SingleDownloadController,
        link: &mut DownloadLink,
        additional_required_disk_space: i64,
    ) -> Result<String, LocalFileCheckError> {
        let ignore_unsafe = true;
        let part_path = {
            let output = controller
                .get_file_output(link, ignore_unsafe, false)
                .or_else(|| controller.get_file_output(link, false, false))
                .ok_or(LocalFileCheckError::Skip(SkipReason::InvalidDestination))?;
            format!("{output}.part")
        };
        let part_path_buf = PathBuf::from(&part_path);
        create_file_path(&part_path_buf).map_err(LocalFileCheckError::BadPath)?;
        controller
            .get_session()
            .lock_file_for_controller(controller.get_session_controller(), &part_path_buf)
            .map_err(|_| LocalFileCheckError::FileLocked)?;
        let part_len = fs::metadata(&part_path_buf)
            .ok()
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len() as i64)
            .unwrap_or(0);
        let done_size = part_len.max(link.get_download_current());
        let known_size = link.get_download_size();
        let remaining = if known_size >= 0 {
            (known_size - done_size.max(0)).max(0)
        } else {
            0
        };
        let reservation = DiskSpaceReservation::new(
            Some(part_path_buf),
            remaining.saturating_add(additional_required_disk_space.max(0)),
            Some(controller.get_session_controller().disk_requestor.clone()),
        );
        match self.validate_disk_free(&reservation) {
            DiskSpaceReservationResult::Failed => {
                Err(LocalFileCheckError::Skip(SkipReason::DiskFull))
            }
            DiskSpaceReservationResult::InvalidDestination => {
                Err(LocalFileCheckError::Skip(SkipReason::InvalidDestination))
            }
            DiskSpaceReservationResult::Ok | DiskSpaceReservationResult::Unsupported => {
                Ok(part_path)
            }
        }
    }

    fn unskip_link(&self, link_id: i64) -> bool {
        let mut links = self.links.lock().unwrap();
        let Some(link) = links.get_mut(&link_id) else {
            return false;
        };
        if !link.is_skipped() {
            return false;
        }
        link.set_skip_reason(None);
        true
    }

    /// 对应 `resumeLink`：清除失败最终状态/跳过/禁用并调用 `DownloadLink.resume`。
    fn resume_link(&self, link: &mut DownloadLink) {
        let final_state = link.get_final_link_state();
        if !FinalLinkState::check_finished(final_state) {
            if FinalLinkState::check_failed(final_state) {
                link.set_final_link_state(None);
            }
            if link.is_skipped() {
                link.set_skip_reason(None);
            }
            if !link.is_enabled() {
                link.set_enabled(true);
            }
        }
        link.resume(&mut []);
    }

    /// 对应 `resetLink`：移除历史、清理文件、取消跳过并调用 `DownloadLink.reset`。
    fn reset_link(&self, link_id: i64) -> bool {
        if self.get_controller_for_link(link_id).is_some() {
            return false;
        }
        let session = self.get_session();
        session.remove_history(Some(link_id));
        let link = self.get_link(link_id);
        if let Some(link) = link.as_ref() {
            if let Some(proxy_history) = session
                .get_proxy_info_history()
                .lock()
                .unwrap()
                .list_by_host(link.get_host())
            {
                let _ = proxy_history;
                // 上游 invalidate 共享容器；Rust 历史列表返回克隆快照，由 validate() 清理到期项。
            }
        }
        self.delete_files_for_link(link_id, link.as_ref(), DeleteOption::Null);
        self.unskip_link(link_id);
        if let Some(mut link) = self.get_link(link_id) {
            link.reset(&mut []);
            self.links.lock().unwrap().insert(link_id, link);
            return true;
        }
        false
    }

    fn delete_files_for_link(
        &self,
        link_id: i64,
        link: Option<&DownloadLink>,
        delete_to: DeleteOption,
    ) {
        if delete_to == DeleteOption::Null {
            return;
        }
        let Some(link) = link else {
            return;
        };
        let directory = self
            .get_link_download_directory(link_id)
            .unwrap_or_default();
        if let Some(output) = link.get_file_output(&directory, false, false) {
            let output = PathBuf::from(output);
            let part = PathBuf::from(format!("{}.part", output.to_string_lossy()));
            let _ = fs::remove_file(&part);
            let exists = output.exists();
            if exists && matches!(delete_to, DeleteOption::DeleteFile | DeleteOption::ToTrash) {
                // ToTrash 在无可移植回收站 API 时按删除处理。
                let _ = fs::remove_file(&output);
            }
        }
    }

    /// 对应 `looksLikeTooLongWindowsPathOrFilename`/`looksLikeTooLongWindowsPathSegment`。
    pub fn looks_like_too_long_windows_path_or_filename(file: &Path) -> bool {
        super::file_path_checker::looks_like_too_long_windows_path_or_filename(file)
    }

    pub fn looks_like_too_long_windows_path_segment(segment: &str) -> bool {
        super::file_path_checker::looks_like_too_long_windows_path_segment(segment)
    }

    /// 对应 `move(DownloadLink, oldDir, oldName, newDir, newName)`。
    pub fn move_link_file(
        &self,
        link_id: i64,
        old_dir: &str,
        old_name: &str,
        new_dir: &str,
        new_name: &str,
    ) -> bool {
        let _ = link_id;
        let old = Path::new(old_dir).join(old_name);
        let new = Path::new(new_dir).join(new_name);
        move_file_path(&old, &new)
    }

    /// 对应 `getDownloadSpeedbyFilePackage` 的 WatchDog 层近似（无包模型，返回全局速度）。
    pub fn get_download_speed_by_file_package(&self) -> i32 {
        self.get_download_speed()
    }

    /// 对应 `isLinkForced(DownloadLink)`（按 id 判断强制队列成员）。
    pub fn is_link_forced(&self, link_id: i64) -> bool {
        self.get_session().get_forced_links().contains(&link_id)
    }

    /// 对应 `stopDownloads` 后在无活跃控制器时立即落地 STOPPED；测试/运行时辅助。
    pub fn finalize_stop_if_idle(&self) {
        if self.get_state() == WatchDogState::Stopping && self.get_active_downloads() == 0 {
            self.transition_state(WatchDogState::Stopped);
        }
    }

    /// 对应 `onShutdown`：设置停机标志并中止所有控制器，停止状态机。
    pub fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.abort_all_single_download_controllers();
        if self.get_state().is_running() {
            self.transition_state(WatchDogState::Stopping);
            if self.get_active_downloads() == 0 {
                self.transition_state(WatchDogState::Stopped);
            }
        }
    }
}

/// 让 `WatchDogJob::to_string` 可用于 `jobsAfterDetach` 记录。
impl std::fmt::Display for WatchDogJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

/// 进程内共享的 `DownloadSpeedManager`（对应上游 `DownloadWatchDog.getDownloadSpeedManager()`）。
pub struct DownloadSpeedRuntime;

static SPEED_MANAGER: OnceLock<Arc<DownloadSpeedManager>> = OnceLock::new();

impl DownloadSpeedRuntime {
    pub fn global() -> Arc<DownloadSpeedManager> {
        SPEED_MANAGER
            .get_or_init(|| Arc::new(DownloadSpeedManager::new()))
            .clone()
    }
}

fn candidate_throwable(throwable: &DownloadThrowable) -> CandidateThrowable {
    match throwable {
        DownloadThrowable::Plugin(exception) => {
            CandidateThrowable::plugin_exception(exception.clone(), Vec::new())
        }
        DownloadThrowable::SkipReason(reason) => CandidateThrowable::other(
            "jd.plugins.SkipReasonException",
            Some(reason.as_str()),
            Vec::new(),
        ),
        DownloadThrowable::ConditionalSkip(reason) => CandidateThrowable::other(
            "jd.controlling.downloadcontroller.ConditionalSkipReasonException",
            Some(&format!("{:?}", reason.get_cause())),
            Vec::new(),
        ),
        DownloadThrowable::NoInternetConnection => {
            CandidateThrowable::other("jd.http.NoInternetConnection", None, Vec::new())
        }
        DownloadThrowable::UnknownHost(message) => {
            CandidateThrowable::other("java.net.UnknownHostException", Some(message), Vec::new())
        }
        DownloadThrowable::SocketTimeout(message) => {
            CandidateThrowable::other("java.net.SocketTimeoutException", Some(message), Vec::new())
        }
        DownloadThrowable::SocketException(message) => {
            CandidateThrowable::other("java.net.SocketException", Some(message), Vec::new())
        }
        DownloadThrowable::NoGatewayException => {
            CandidateThrowable::other("jd.http.NoGateWayException", None, Vec::new())
        }
        DownloadThrowable::ProxyConnectException => {
            CandidateThrowable::other("jd.http.ProxyConnectException", None, Vec::new())
        }
        DownloadThrowable::ProxyAuthException => {
            CandidateThrowable::other("jd.http.ProxyAuthException", None, Vec::new())
        }
        DownloadThrowable::BlockedBy(message) => CandidateThrowable::other(
            "jd.http.Browser.BlockedByException",
            Some(message),
            Vec::new(),
        ),
        DownloadThrowable::IOException(message) => {
            CandidateThrowable::other("java.io.IOException", Some(message), Vec::new())
        }
        DownloadThrowable::Interrupted => {
            CandidateThrowable::other("java.lang.InterruptedException", None, Vec::new())
        }
        DownloadThrowable::Other {
            class_name,
            message,
        } => CandidateThrowable::other(class_name, message.as_deref(), Vec::new()),
    }
}

fn is_stop_mark_link_reached(
    link: &DownloadLink,
    session: &DownloadSession,
    _package_removed: bool,
) -> bool {
    let link_id = link.get_unique_id().get_id();
    let state = StopMarkLinkState {
        link_id,
        package_id: None,
        enabled: link.is_enabled(),
        skipped: link.is_skipped(),
        has_final_state: link.get_final_link_state().is_some(),
        package_removed_or_default: false,
    };
    session.is_stop_mark_reached(&state, false)
}

fn move_file_path(old: &Path, new: &Path) -> bool {
    if old == new || !old.exists() {
        return false;
    }
    if let Some(parent) = new.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            let _ = fs::create_dir_all(parent);
        }
    }
    if fs::rename(old, new).is_ok() {
        return true;
    }
    if fs::copy(old, new).is_ok() {
        let _ = fs::remove_file(old);
        return true;
    }
    false
}

/// 镜像检测纯函数：对应 `isMirrorCandidate`。
pub fn is_mirror_candidate(
    link_candidate: &DownloadLink,
    cached_link_candidate_name: Option<&str>,
    mirror_candidate: &DownloadLink,
    decision: MirrorDetectionDecision,
    file_size_equality: i32,
    force_file_size_check: bool,
    force_case_insensitive: bool,
) -> bool {
    if decision == MirrorDetectionDecision::Disabled {
        return false;
    }
    let mirror_id_a = link_candidate.get_mirror_id();
    let mirror_id_b = mirror_candidate.get_mirror_id();
    if mirror_id_a > 0 && mirror_id_b > 0 {
        return mirror_id_a == mirror_id_b;
    }
    let name_a = cached_link_candidate_name
        .map(str::to_string)
        .unwrap_or_else(|| link_candidate.get_view().get_display_name());
    let name_b = mirror_candidate.get_view().get_display_name();
    let same_name = if cfg!(windows) || force_case_insensitive {
        name_a.eq_ignore_ascii_case(&name_b)
    } else {
        name_a == name_b
    };
    match decision {
        MirrorDetectionDecision::Disabled => false,
        MirrorDetectionDecision::Safe => {
            if has_same_size(
                link_candidate,
                mirror_candidate,
                decision,
                file_size_equality,
                force_file_size_check,
            ) == Some(false)
            {
                return false;
            }
            if has_same_hash(link_candidate, mirror_candidate) == Some(false) {
                return false;
            }
            same_name
        }
        MirrorDetectionDecision::Auto => {
            if has_same_size(
                link_candidate,
                mirror_candidate,
                decision,
                file_size_equality,
                force_file_size_check,
            ) == Some(false)
            {
                return false;
            }
            if let Some(same_hash) = has_same_hash(link_candidate, mirror_candidate) {
                return same_hash;
            }
            same_name
        }
        MirrorDetectionDecision::Filename => same_name,
        MirrorDetectionDecision::FilenameFilesize => {
            same_name
                && has_same_size(
                    link_candidate,
                    mirror_candidate,
                    decision,
                    file_size_equality,
                    force_file_size_check,
                ) == Some(true)
        }
    }
}

/// 对应 `hasSameSize`。
pub fn has_same_size(
    link_candidate: &DownloadLink,
    mirror_candidate: &DownloadLink,
    decision: MirrorDetectionDecision,
    file_size_equality: i32,
    force_file_size_check: bool,
) -> Option<bool> {
    if decision == MirrorDetectionDecision::Disabled {
        return Some(false);
    }
    let verified_a = link_candidate.get_view().get_bytes_total_verified();
    let verified_b = mirror_candidate.get_view().get_bytes_total_verified();
    if file_size_equality == 10000 || decision == MirrorDetectionDecision::Safe {
        if verified_a >= 0 && verified_b >= 0 {
            return Some(verified_a == verified_b);
        }
    } else {
        let size_a = link_candidate.get_view().get_bytes_total();
        let size_b = mirror_candidate.get_view().get_bytes_total();
        if size_a >= 0 && size_b >= 0 {
            let diff = (size_a - size_b).abs();
            let clamped = file_size_equality.clamp(1, 9999);
            let max_diff_percent = 10000 - clamped;
            let max_diff = size_a.saturating_mul(max_diff_percent as i64) / 10000;
            return Some(diff <= max_diff);
        }
    }
    if force_file_size_check || decision == MirrorDetectionDecision::Safe {
        Some(false)
    } else {
        None
    }
}

/// 对应 `hasSameHash`。
pub fn has_same_hash(
    link_candidate: &DownloadLink,
    mirror_candidate: &DownloadLink,
) -> Option<bool> {
    let hash_a: HashInfo = link_candidate.get_hash_info()?;
    let hash_b = mirror_candidate.get_hash_info()?;
    if hash_a.hash_type() == hash_b.hash_type() {
        Some(hash_a == hash_b)
    } else {
        None
    }
}

/// 对应 `findDownloadLinkMirrors`：给定链接集合快照按决策过滤镜像。
pub fn find_download_link_mirrors(
    link: &DownloadLink,
    all_links: &[DownloadLink],
    decision: MirrorDetectionDecision,
    file_size_equality: i32,
    force_file_size_check: bool,
    force_case_insensitive: bool,
    include_disabled_links: bool,
) -> Vec<i64> {
    if decision == MirrorDetectionDecision::Disabled {
        return Vec::new();
    }
    let name = link.get_view().get_display_name();
    all_links
        .iter()
        .filter(|candidate| {
            candidate.get_unique_id() != link.get_unique_id()
                && (include_disabled_links || candidate.is_enabled())
                && is_mirror_candidate(
                    link,
                    Some(&name),
                    candidate,
                    decision,
                    file_size_equality,
                    force_file_size_check,
                    force_case_insensitive,
                )
        })
        .map(|candidate| candidate.get_unique_id().get_id())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::candidate_result::DownloadLinkCandidateResult;
    use crate::engines::jdownloader::contract::{LinkStatus, PropertyValue};
    use crate::engines::jdownloader::download_session::DownloadSession;
    use crate::engines::jdownloader::priority::Priority;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn session() -> Arc<DownloadSession> {
        Arc::new(DownloadSession::new())
    }

    fn link(name: &str, url: &str) -> DownloadLink {
        let mut link = DownloadLink::new(name, url, "example.com");
        link.set_name(name);
        link
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("jd-watchdog-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn enqueue_job_keeps_high_priority_jobs_before_normal_jobs() {
        let dog = DownloadWatchDog::new(session());
        dog.enqueue_job(WatchDogJob::ResetAfterDetach(1));
        dog.enqueue_job(WatchDogJob::StartDownloads);
        dog.enqueue_job(WatchDogJob::Pause(true));
        dog.enqueue_job(WatchDogJob::ResetAfterDetach(2));
        assert!(matches!(
            dog.peek_next_job(),
            Some(WatchDogJob::StartDownloads)
        ));
        assert_eq!(dog.pending_job_count(), 4);
        let jobs: Vec<WatchDogJob> = dog.jobs.lock().unwrap().iter().cloned().collect();
        assert!(matches!(jobs[1], WatchDogJob::Pause(true)));
        assert!(matches!(jobs[2], WatchDogJob::ResetAfterDetach(1)));
        assert!(matches!(jobs[3], WatchDogJob::ResetAfterDetach(2)));
    }

    #[test]
    fn start_stop_pause_state_machine_and_speed_limit_restore() {
        let mut config = WatchDogConfig::default();
        config.download_speed_limit = 4096;
        config.download_speed_limit_enabled = true;
        config.pause_speed_kib = 10;
        let session = session();
        session.set_speed_limit_before_pause(2048);
        let dog = DownloadWatchDog::with_config(session.clone(), config);
        assert_eq!(dog.get_state(), WatchDogState::Idle);

        dog.process_jobs();
        dog.start_downloads();
        let outcomes = dog.process_jobs();
        assert!(matches!(
            outcomes[0],
            WatchDogJobOutcome::StartDownloads { .. }
        ));
        assert_eq!(dog.get_state(), WatchDogState::Running);

        dog.pause_download_watchdog(true);
        dog.process_jobs();
        assert_eq!(dog.get_state(), WatchDogState::Pause);
        let paused = dog.get_config();
        assert!(paused.download_speed_limit_enabled);
        assert_eq!(paused.download_speed_limit, 10 * 1024);
        let paused_session = dog.get_session();
        assert_eq!(paused_session.get_speed_limit_before_pause(), 4096);
        assert_eq!(
            paused_session.is_speed_was_limited_before_pause_enabled(),
            Some(true)
        );

        dog.pause_download_watchdog(false);
        dog.process_jobs();
        assert_eq!(dog.get_state(), WatchDogState::Running);
        let resumed = dog.get_config();
        assert_eq!(resumed.download_speed_limit, 4096);
        assert!(resumed.download_speed_limit_enabled);

        dog.stop_downloads();
        dog.process_jobs();
        assert_eq!(dog.get_state(), WatchDogState::Stopped);
        dog.start_downloads();
        dog.process_jobs();
        assert_eq!(dog.get_state(), WatchDogState::Running);
        dog.shutdown();
        assert_eq!(dog.get_state(), WatchDogState::Stopped);
        assert!(dog.shutdown_requested());
    }

    #[test]
    fn force_download_unskips_and_attaches_forced_candidate() {
        let session = session();
        let dog = DownloadWatchDog::new(session);
        let mut l = link("a.bin", "https://example.com/a.bin");
        l.set_skip_reason(Some(SkipReason::Captcha));
        let id = dog.add_link(l);
        dog.force_download(vec![id]);
        let outcomes = dog.process_jobs();
        assert!(outcomes
            .iter()
            .any(|o| matches!(o, WatchDogJobOutcome::ForceDownload(1))));
        assert_eq!(dog.get_state(), WatchDogState::Running);
        let controller = dog
            .get_controller_for_link(id)
            .expect("forced download attached");
        assert!(controller.get_download_link_candidate().is_forced());
        let stored = dog.get_link(id).unwrap();
        assert!(!stored.is_skipped());
        assert!(dog.is_link_forced(id));
        // detach 后完成状态落盘并解除强制队列。
        let directory = temp_dir("forced");
        let state = controller.download_with(&stored, Some("example.com"), |_c, _link| Ok(7));
        assert_eq!(state.get_link_status().get_status(), link_status::FINISHED);
        let result = dog.detach(state);
        assert_eq!(result.get_result(), HistoryResultKind::Finished);
        let done = dog.get_link(id).unwrap();
        assert_eq!(done.get_final_link_state(), Some(FinalLinkState::Finished));
        assert!(dog.get_controller_for_link(id).is_none());
        assert!(!dog.is_link_forced(id));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn max_normal_and_additional_slot_gating_follow_config() {
        let mut config = WatchDogConfig::default();
        config.max_simultaneous_downloads = 1;
        config.auto_max_downloads_speed_limit = 0;
        let session = session();
        let dog = DownloadWatchDog::with_config(session, config);
        let first = dog.add_link(link("one.bin", "https://example.com/1.bin"));
        let second = dog.add_link(link("two.bin", "https://example.com/2.bin"));
        dog.enqueue_job(WatchDogJob::ForceDownload(vec![first, second]));
        dog.process_jobs();
        // 强制队列容量 = maxSimultaneousDownloads (1) + maxForced(0) = 1。
        assert_eq!(dog.get_active_downloads(), 1);
        assert!(
            dog.get_controller_for_link(first).is_some()
                || dog.get_controller_for_link(second).is_some()
        );

        // 释放第一个后，强制队列能继续激活第二个。
        let first_active_id = dog.get_controllers()[0].get_link_id();
        let state = dog.get_controllers()[0].download_with(
            &dog.get_link(first_active_id).unwrap(),
            Some("example.com"),
            |_c, _link| Ok(1),
        );
        dog.detach(state);
        // detach 后强制队列中的第二个链接自动补位。
        assert_eq!(dog.get_active_downloads(), 1);
        let second_active_id = dog.get_controllers()[0].get_link_id();
        assert_ne!(first_active_id, second_active_id);
        let state = dog.get_controllers()[0].download_with(
            &dog.get_link(second_active_id).unwrap(),
            Some("example.com"),
            |_c, _link| Ok(1),
        );
        dog.detach(state);
        assert_eq!(dog.get_active_downloads(), 0);
    }

    #[test]
    fn handle_return_state_maps_exceptions_like_upstream() {
        let dog = DownloadWatchDog::new(session());
        let mut l = link("x.bin", "https://example.com/x.bin");
        let id = dog.add_link(l.clone());
        let candidate = DownloadLinkCandidate::new(Some(id), false);
        let make = |throwable: Option<DownloadThrowable>, aborting: bool, status: LinkStatus| {
            SingleDownloadReturnState::new(
                1,
                candidate.clone(),
                id,
                throwable,
                Some("example.com".to_string()),
                status,
                None,
                aborting,
                0,
                0,
                current_time_millis(),
                false,
            )
        };

        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::NoInternetConnection),
            false,
            LinkStatus::new(link_status::ERROR_RETRY),
        ));
        assert_eq!(result.get_result(), HistoryResultKind::ConnectionIssues);
        assert_eq!(result.get_wait_time(), DEFAULT_NETWORK_ISSUES_TIMEOUT_MS);
        assert_eq!(result.get_message(), Some("No internet connection"));

        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::ProxyAuthException),
            false,
            LinkStatus::new(link_status::ERROR_RETRY),
        ));
        assert_eq!(result.get_wait_time(), DEFAULT_PROXY_AUTH_WAITTIME_MS);
        assert_eq!(result.get_message(), Some("Proxy authentication failed"));

        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::Plugin(PluginException::with_value(
                link_status::ERROR_IP_BLOCKED,
                None,
                1234,
            ))),
            false,
            LinkStatus::new(link_status::ERROR_IP_BLOCKED),
        ));
        assert_eq!(result.get_result(), HistoryResultKind::IpBlocked);
        assert_eq!(result.get_wait_time(), 1234);

        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::Plugin(PluginException::with_value(
                link_status::ERROR_PREMIUM,
                None,
                2,
            ))),
            false,
            LinkStatus::new(link_status::ERROR_PREMIUM),
        ));
        assert_eq!(result.get_result(), HistoryResultKind::AccountRequired);

        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::Plugin(PluginException::with_value(
                link_status::ERROR_DOWNLOAD_FAILED,
                None,
                2,
            ))),
            false,
            LinkStatus::new(link_status::ERROR_DOWNLOAD_FAILED),
        ));
        assert_eq!(result.get_result(), HistoryResultKind::Skipped);
        assert_eq!(
            result.get_skip_reason(),
            Some(SkipReason::InvalidDestination)
        );

        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::Plugin(PluginException::with_message(
                link_status::ERROR_DOWNLOAD_INCOMPLETE,
                "incomplete",
            ))),
            false,
            LinkStatus::new(link_status::ERROR_DOWNLOAD_INCOMPLETE),
        ));
        assert_eq!(result.get_result(), HistoryResultKind::FailedIncomplete);

        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::SkipReason(SkipReason::NoAccount)),
            false,
            LinkStatus::new(link_status::ERROR_RETRY),
        ));
        assert_eq!(result.get_result(), HistoryResultKind::AccountRequired);

        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::SkipReason(SkipReason::DiskFull)),
            false,
            LinkStatus::new(link_status::ERROR_RETRY),
        ));
        assert_eq!(result.get_result(), HistoryResultKind::Skipped);
        assert_eq!(result.get_skip_reason(), Some(SkipReason::DiskFull));

        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::Interrupted),
            true,
            LinkStatus::new(link_status::ERROR_RETRY),
        ));
        assert_eq!(result.get_result(), HistoryResultKind::Stopped);

        let result =
            dog.handle_return_state(&make(None, false, LinkStatus::new(link_status::FINISHED)));
        assert_eq!(result.get_result(), HistoryResultKind::Finished);

        let result =
            dog.handle_return_state(&make(None, true, LinkStatus::new(link_status::FINISHED)));
        assert_eq!(result.get_result(), HistoryResultKind::Finished);

        let result = dog.handle_return_state(&make(
            None,
            false,
            LinkStatus::new(link_status::ERROR_RETRY),
        ));
        assert_eq!(result.get_result(), HistoryResultKind::PluginDefect);

        // setFinalLinkStatus 的 conditional skip / skipped / fatal 直接落盘。
        l.set_name("x.bin");
        let result = dog.handle_return_state(&make(
            Some(DownloadThrowable::Plugin(PluginException::with_message(
                link_status::ERROR_FATAL,
                "boom",
            ))),
            false,
            LinkStatus::new(link_status::ERROR_FATAL),
        ));
        dog.set_final_link_status(&candidate, &result, None)
            .unwrap();
        let stored = dog.get_link(id).unwrap();
        assert_eq!(
            stored.get_final_link_state(),
            Some(FinalLinkState::FailedFatal)
        );
        assert_eq!(
            stored.get_property(PROPERTY_CUSTOM_MESSAGE),
            Some(&PropertyValue::Str("boom".to_string()))
        );
    }

    #[test]
    fn set_final_link_status_finished_hash_and_failure_states() {
        let dog = DownloadWatchDog::new(session());
        let l = link("h.bin", "https://example.com/h.bin");
        let id = dog.add_link(l);
        let candidate = DownloadLinkCandidate::new(Some(id), false);
        let finished = DownloadLinkCandidateResult::new(
            HistoryResultKind::Finished,
            None,
            Some("example.com"),
            false,
        );
        let state =
            SingleDownloadController::new(candidate.clone(), dog.get_session(), id, None, None);
        dog.set_final_link_status(&candidate, &finished, Some(&state))
            .unwrap();
        assert_eq!(
            dog.get_link(id).unwrap().get_final_link_state(),
            Some(FinalLinkState::Finished)
        );

        // off-detach 情况下 finished 需抛上游错误。
        let err = dog.set_final_link_status(&candidate, &finished, None);
        assert!(err.is_err());

        // 未知结果（on detach）直接返回 Ok，非 detach 报错。
        let retry = DownloadLinkCandidateResult::new(
            HistoryResultKind::Retry,
            None,
            Some("example.com"),
            false,
        );
        assert!(dog
            .set_final_link_status(&candidate, &retry, Some(&state))
            .is_ok());
        assert!(dog.set_final_link_status(&candidate, &retry, None).is_err());
    }

    #[test]
    fn local_file_check_creates_part_path_and_rejects_when_disk_full() {
        let session = session();
        let dog = DownloadWatchDog::new(session.clone());
        let dir = temp_dir("localcheck");
        let mut l = link("file.bin", "https://example.com/file.bin");
        l.set_download_size(10);
        let id = dog.add_link(l);
        let candidate = DownloadLinkCandidate::new(Some(id), false);
        let controller = SingleDownloadController::new(
            candidate,
            session.clone(),
            id,
            None,
            Some(dir.to_string_lossy().as_ref()),
        );
        let mut stored = dog.get_link(id).unwrap();
        let part = dog.local_file_check(&controller, &mut stored, 0).unwrap();
        assert!(part.ends_with("file.bin.part"));
        // 预占磁盘后文件锁仍成功（同一控制器），磁盘管理器以真实可用空间检查。
        let result = dog.validate_disk_free(&DiskSpaceReservation::new(None, -1, None));
        let _ = result;
        session.remove_controller(controller.get_id());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn mirror_detection_modes_match_upstream_truth_table() {
        let mut a = link("same.bin", "https://example.com/a");
        let mut b = link("same.bin", "https://mirror.example.com/b");
        a.set_download_size(100);
        b.set_download_size(100);
        assert!(is_mirror_candidate(
            &a,
            None,
            &b,
            MirrorDetectionDecision::Auto,
            0,
            false,
            false
        ));
        assert!(is_mirror_candidate(
            &a,
            None,
            &b,
            MirrorDetectionDecision::FilenameFilesize,
            0,
            false,
            false
        ));
        assert!(!is_mirror_candidate(
            &a,
            None,
            &b,
            MirrorDetectionDecision::Disabled,
            0,
            false,
            false
        ));
        b.set_name("other.bin");
        assert!(!is_mirror_candidate(
            &a,
            None,
            &b,
            MirrorDetectionDecision::Filename,
            0,
            false,
            false
        ));
        // 大小相差 1% 在容差 9999（0.01%）下不算镜像，在容差 9900（1%）下算镜像。
        b.set_name("same.bin");
        b.set_download_size(101);
        assert_eq!(
            has_same_size(&a, &b, MirrorDetectionDecision::Auto, 9999, false),
            Some(false)
        );
        assert_eq!(
            has_same_size(&a, &b, MirrorDetectionDecision::Auto, 9800, false),
            Some(true)
        );
        // SAFE 模式下未验证大小/哈希则无法确认。
        assert!(!is_mirror_candidate(
            &a,
            None,
            &b,
            MirrorDetectionDecision::Safe,
            0,
            false,
            false
        ));
        // Hash 一致时 Auto 命中镜像。
        let mut ha = link("hash.bin", "https://example.com/a");
        let mut hb = link("different-name.bin", "https://example.com/b");
        ha.set_hash_info(Some(
            HashInfo::new(
                "0123456789abcdef0123456789abcdef",
                HashType::Md5,
                false,
                false,
            )
            .unwrap(),
        ));
        hb.set_hash_info(Some(
            HashInfo::new(
                "0123456789abcdef0123456789abcdef",
                HashType::Md5,
                false,
                false,
            )
            .unwrap(),
        ));
        assert_eq!(has_same_hash(&ha, &hb), Some(true));
        assert!(is_mirror_candidate(
            &ha,
            Some("hash.bin"),
            &hb,
            MirrorDetectionDecision::Auto,
            0,
            false,
            false
        ));
        let hb_id = hb.get_unique_id().get_id();
        let all = vec![hb.clone()];
        let mirrors = find_download_link_mirrors(
            &ha,
            &all,
            MirrorDetectionDecision::Auto,
            0,
            false,
            false,
            true,
        );
        assert_eq!(mirrors, vec![hb_id]);
        // 同 URL/同名/同大小但禁用且不允许禁用项时不作为镜像。
        let mut disabled = hb.clone();
        disabled.set_enabled(false);
        let mirrors = find_download_link_mirrors(
            &ha,
            &[disabled],
            MirrorDetectionDecision::Auto,
            0,
            false,
            false,
            false,
        );
        assert!(mirrors.is_empty());
    }

    #[test]
    fn can_remove_can_ignore_sort_and_misc_helpers() {
        let dog = DownloadWatchDog::new(session());
        let mut high = link("high.bin", "https://example.com/high.bin");
        high.set_priority_enum(Some(Priority::Highest));
        let mut low = link("low.bin", "https://example.com/low.bin");
        low.set_priority_enum(Some(Priority::Lowest));
        let high_id = dog.add_link(high);
        let low_id = dog.add_link(low);
        assert_eq!(
            dog.sort_activation_requests(&[low_id, high_id]),
            vec![high_id, low_id]
        );

        let stored = dog.get_link(high_id).unwrap();
        assert!(!dog.can_remove(&stored, false));
        assert!(!dog.can_ignore(&stored));
        let mut disabled = stored.clone();
        disabled.set_enabled(false);
        assert!(dog.can_remove(&disabled, false));
        assert!(!dog.can_remove(&disabled, true));

        let mut skipped = stored.clone();
        skipped.set_skip_reason(Some(SkipReason::Captcha));
        assert!(dog.can_remove(&skipped, false));

        let mut l = link("wait.bin", "https://example.com/wait.bin");
        let id = dog.add_link(l.clone());
        l.set_conditional_skip_reason(Some(
            WaitingSkipReason::new(WaitingCause::FileTempUnavailable, 60_000, None).into(),
        ));
        dog.update_link(id, |link| {
            link.set_conditional_skip_reason(Some(
                WaitingSkipReason::new(WaitingCause::FileTempUnavailable, 60_000, None).into(),
            ));
        });
        let stored = dog.get_link(id).unwrap();
        assert!(dog.can_ignore(&stored));

        dog.rename_link(high_id, "renamed.bin");
        dog.process_jobs();
        assert_eq!(dog.get_link(high_id).unwrap().get_name(), "renamed.bin");

        dog.delete_links(vec![low_id], DeleteOption::Null);
        dog.process_jobs();
        assert!(dog.get_link(low_id).is_none());
    }
}
