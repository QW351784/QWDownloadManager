//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/SingleDownloadController.java`
//! 与 `SingleDownloadReturnState.java`：
//! - `SingleDownloadSession`：会话下载目录/文件名与 `getFileOutput` 纯逻辑；
//! - `DownloadThrowable`：控制器异常分类（PluginException/SkipReason/ConditionalSkip/网络/IO）；
//! - `SingleDownloadReturnState`：下载返回快照；
//! - `SingleDownloadController`：候选绑定、会话控制器注册/释放、中止、处理插件、
//!   `download(runner)` 生命周期与返回状态构造。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//!
//! 说明：上游 `Browser`/`PluginForHost` 真实实例在 Rust 侧以插件 host 字符串与
//! `SingleDownloadRunner` 闭包表达；线程中断以 `AtomicBool` 表达；`PluginProgressTask`/
//! `LogController`/事件发送由 `DownloadWatchDog` 承担。

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use super::candidate_selector::DownloadLinkCandidate;
use super::contract::{
    current_time_millis, link_status, DownloadLink, LinkStatus, PluginException,
};
use super::download_session::{DownloadSession, SessionController};
use super::download_speed_manager::ThrottledConnection;
use super::hash::HashResult;
use super::skip_reason::SkipReason;
use super::waiting_skip_reason::LinkConditionalSkipReason;

/// 对应 `SingleDownloadController` 捕获的顶层 Java `Throwable` 分类。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadThrowable {
    /// `jd.plugins.PluginException`。
    Plugin(PluginException),
    /// `SkipReasonException`。
    SkipReason(SkipReason),
    /// `ConditionalSkipReasonException`。
    ConditionalSkip(LinkConditionalSkipReason),
    /// `NoInternetConnection`（或携带离线原因的 BrowserException）。
    NoInternetConnection,
    /// `java.net.UnknownHostException`。
    UnknownHost(String),
    /// `java.net.SocketTimeoutException`。
    SocketTimeout(String),
    /// `java.net.SocketException`。
    SocketException(String),
    /// `jd.http.NoGateWayException`。
    NoGatewayException,
    /// `ProxyConnectException`。
    ProxyConnectException,
    /// `ProxyAuthException`。
    ProxyAuthException,
    /// `jd.http.Browser.BlockedByException`（参数为 blockedBy 标签）。
    BlockedBy(String),
    /// 一般 `java.io.IOException`。
    IOException(String),
    /// `java.lang.InterruptedException`。
    Interrupted,
    /// 其它未分类 `Throwable`。
    Other {
        class_name: String,
        message: Option<String>,
    },
}

impl DownloadThrowable {
    pub fn other(class_name: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Other {
            class_name: class_name.into(),
            message: Some(message.into()),
        }
    }

    pub fn plugin(exception: PluginException) -> Self {
        Self::Plugin(exception)
    }

    pub fn message(&self) -> Option<String> {
        match self {
            Self::Plugin(exception) => exception.message().map(str::to_string),
            Self::UnknownHost(message)
            | Self::SocketTimeout(message)
            | Self::SocketException(message)
            | Self::BlockedBy(message)
            | Self::IOException(message) => Some(message.clone()),
            Self::Other { message, .. } => message.clone(),
            _ => None,
        }
    }

    /// 上游 `isConnectionOffline` 中无需网络探测即可判定的离线/中断分类。
    pub fn forces_offline(&self) -> bool {
        matches!(
            self,
            Self::NoInternetConnection
                | Self::UnknownHost(_)
                | Self::NoGatewayException
                | Self::SocketException(_)
        )
    }
}

/// 对应 `SingleDownloadReturnState`：控制器 id、候选、异常、最新插件与时间戳。
#[derive(Clone, Debug)]
pub struct SingleDownloadReturnState {
    controller_id: i64,
    candidate: DownloadLinkCandidate,
    link_id: i64,
    caught_throwable: Option<DownloadThrowable>,
    latest_plugin_host: Option<String>,
    time_stamp: i64,
    link_status: LinkStatus,
    hash_result: Option<HashResult>,
    aborting: bool,
    size_before: i64,
    bytes_loaded: i64,
    started_at: i64,
    resumed: bool,
}

impl SingleDownloadReturnState {
    pub fn new(
        controller_id: i64,
        candidate: DownloadLinkCandidate,
        link_id: i64,
        caught_throwable: Option<DownloadThrowable>,
        latest_plugin_host: Option<String>,
        link_status: LinkStatus,
        hash_result: Option<HashResult>,
        aborting: bool,
        size_before: i64,
        bytes_loaded: i64,
        started_at: i64,
        resumed: bool,
    ) -> Self {
        Self {
            controller_id,
            candidate,
            link_id,
            caught_throwable,
            latest_plugin_host,
            time_stamp: current_time_millis(),
            link_status,
            hash_result,
            aborting,
            size_before,
            bytes_loaded,
            started_at,
            resumed,
        }
    }

    pub fn get_controller_id(&self) -> i64 {
        self.controller_id
    }

    pub fn get_download_link_id(&self) -> i64 {
        self.link_id
    }

    pub fn get_download_link_candidate(&self) -> &DownloadLinkCandidate {
        &self.candidate
    }

    pub fn get_caught_throwable(&self) -> Option<&DownloadThrowable> {
        self.caught_throwable.as_ref()
    }

    pub fn get_latest_plugin_host(&self) -> Option<&str> {
        self.latest_plugin_host.as_deref()
    }

    pub fn get_time_stamp(&self) -> i64 {
        self.time_stamp
    }

    pub fn get_link_status(&self) -> &LinkStatus {
        &self.link_status
    }

    pub fn get_hash_result(&self) -> Option<&HashResult> {
        self.hash_result.as_ref()
    }

    pub fn is_aborting(&self) -> bool {
        self.aborting
    }

    pub fn get_size_before(&self) -> i64 {
        self.size_before
    }

    pub fn get_bytes_loaded(&self) -> i64 {
        self.bytes_loaded
    }

    pub fn get_started_at(&self) -> i64 {
        self.started_at
    }

    pub fn is_resumed(&self) -> bool {
        self.resumed
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SingleDownloadSession {
    download_directory: Option<String>,
    download_filename: Option<String>,
}

impl SingleDownloadSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// 对应 `setSessionDownloadDirectory(String downloadDirectory)`（可为 null）。
    pub fn set_session_download_directory(&mut self, download_directory: Option<&str>) {
        self.download_directory = download_directory.map(str::to_string);
    }

    pub fn get_session_download_directory(&self) -> Option<&str> {
        self.download_directory.as_deref()
    }

    /// 对应 `setSessionDownloadFilename(String downloadFilename)`：null-safe 相等时直接返回；
    /// 变化后写入并（上游）广播 `NAME` 属性事件。返回是否发生变化。
    pub fn set_session_download_filename(&mut self, download_filename: Option<&str>) -> bool {
        if self.download_filename.as_deref() == download_filename {
            return false;
        }
        self.download_filename = download_filename.map(str::to_string);
        true
    }

    pub fn get_session_download_filename(&self) -> Option<&str> {
        self.download_filename.as_deref()
    }

    /// 对应 `SingleDownloadController.getFileOutput(ignoreUnsafe, ignoreCustom)`：
    /// 会话文件名非空优先；否则回退 `downloadLink.getName(ignoreUnsafe, true)`，null 返回 null。
    /// `ignoreCustom` 为 false 时临时文件名替换显示名，随后追加 `internalTmpFilenameAppend`。
    pub fn get_file_output(
        &self,
        link: &DownloadLink,
        ignore_unsafe: bool,
        ignore_custom: bool,
    ) -> Option<String> {
        let mut name = match self.download_filename.as_deref() {
            Some(value) if !value.is_empty() => value.to_string(),
            _ => link.get_name_opt_with(ignore_unsafe, true)?,
        };
        if !ignore_custom {
            if let Some(tmp_name) = link.get_internal_tmp_filename() {
                if !tmp_name.is_empty() {
                    name = tmp_name.to_string();
                }
            }
            if let Some(append) = link.get_internal_tmp_filename_append() {
                if !append.is_empty() {
                    name.push_str(append);
                }
            }
        }
        let directory = self.download_directory.as_deref().unwrap_or("");
        Some(
            Path::new(directory)
                .join(name)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// 对应 `SingleDownloadController`：候选运行期状态与会话控制器资源句柄。
pub struct SingleDownloadController {
    id: i64,
    candidate: DownloadLinkCandidate,
    link_id: i64,
    session: Arc<DownloadSession>,
    session_controller: SessionController,
    session_options: SingleDownloadSession,
    abort_flag: AtomicBool,
    finished: AtomicBool,
    resumed: AtomicBool,
    processing_plugin: Mutex<Option<String>>,
    link_status: Mutex<LinkStatus>,
    hash_result: Mutex<Option<HashResult>>,
    used_proxy: Mutex<Option<String>>,
    start_timestamp: Mutex<i64>,
    size_before: Mutex<i64>,
    current_speed: AtomicI64,
    traffic: AtomicI64,
    throttle_limit: std::sync::atomic::AtomicI32,
    tasks: Mutex<Vec<String>>,
    jobs_after_detach: Mutex<Vec<String>>,
}

impl SingleDownloadController {
    pub fn new(
        candidate: DownloadLinkCandidate,
        session: Arc<DownloadSession>,
        link_id: i64,
        package_id: Option<i64>,
        download_directory: Option<&str>,
    ) -> Self {
        let session_controller = session.add_controller(link_id, package_id);
        let mut session_options = SingleDownloadSession::new();
        session_options.set_session_download_directory(download_directory);
        Self {
            id: session_controller.id,
            candidate,
            link_id,
            session,
            session_controller,
            session_options,
            abort_flag: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            resumed: AtomicBool::new(false),
            processing_plugin: Mutex::new(None),
            link_status: Mutex::new(LinkStatus::default()),
            hash_result: Mutex::new(None),
            used_proxy: Mutex::new(None),
            start_timestamp: Mutex::new(0),
            size_before: Mutex::new(0),
            current_speed: AtomicI64::new(0),
            traffic: AtomicI64::new(0),
            throttle_limit: std::sync::atomic::AtomicI32::new(0),
            tasks: Mutex::new(Vec::new()),
            jobs_after_detach: Mutex::new(Vec::new()),
        }
    }

    pub fn get_id(&self) -> i64 {
        self.id
    }

    pub fn get_download_link_candidate(&self) -> &DownloadLinkCandidate {
        &self.candidate
    }

    pub fn get_link_id(&self) -> i64 {
        self.link_id
    }

    pub fn get_session_controller(&self) -> &SessionController {
        &self.session_controller
    }

    pub fn get_session(&self) -> &Arc<DownloadSession> {
        &self.session
    }

    pub fn get_queue_item(&self) -> &SingleDownloadSession {
        &self.session_options
    }

    pub fn set_session_download_directory(&mut self, download_directory: Option<&str>) {
        self.session_options
            .set_session_download_directory(download_directory);
    }

    pub fn get_session_download_directory(&self) -> Option<&str> {
        self.session_options.get_session_download_directory()
    }

    pub fn set_session_download_filename(&mut self, download_filename: Option<&str>) -> bool {
        self.session_options
            .set_session_download_filename(download_filename)
    }

    pub fn get_session_download_filename(&self) -> Option<&str> {
        self.session_options.get_session_download_filename()
    }

    pub fn get_file_output(
        &self,
        link: &DownloadLink,
        ignore_unsafe: bool,
        ignore_custom: bool,
    ) -> Option<String> {
        self.session_options
            .get_file_output(link, ignore_unsafe, ignore_custom)
    }

    pub fn get_processing_plugin(&self) -> Option<String> {
        self.processing_plugin.lock().unwrap().clone()
    }

    pub fn set_processing_plugin(&self, plugin_host: Option<&str>) {
        *self.processing_plugin.lock().unwrap() = plugin_host.map(str::to_string);
    }

    /// 对应 `finalizeProcessingPlugin()`：取当前处理插件并清空。
    pub fn finalize_processing_plugin(&self) -> Option<String> {
        self.processing_plugin.lock().unwrap().take()
    }

    pub fn is_aborting(&self) -> bool {
        self.abort_flag.load(Ordering::SeqCst)
    }

    /// 对应 `abort()`：置中止位、清 RECHECKING、仅保留 ERROR_RETRY 位。
    pub fn abort(&self) {
        self.abort_flag.store(true, Ordering::SeqCst);
        let mut status = self.link_status.lock().unwrap();
        status.status = if (status.status & link_status::FINISHED) != 0 {
            link_status::FINISHED
        } else {
            link_status::ERROR_RETRY
        };
        status.error_message = Some("Download aborted".to_string());
        status.value = -1;
    }

    pub fn is_active(&self) -> bool {
        !self.finished.load(Ordering::SeqCst) && !self.is_aborting()
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    pub fn is_resumed(&self) -> bool {
        self.resumed.load(Ordering::SeqCst)
    }

    pub fn set_resumed(&self, resumed: bool) {
        self.resumed.store(resumed, Ordering::SeqCst);
    }

    pub fn get_start_timestamp(&self) -> i64 {
        *self.start_timestamp.lock().unwrap()
    }

    pub fn get_size_before(&self) -> i64 {
        *self.size_before.lock().unwrap()
    }

    /// 对应 `SingleDownloadController.getDownloadLink().getView().getSpeedBps()` 的实时速度源。
    pub fn get_current_speed(&self) -> i64 {
        self.current_speed.load(Ordering::SeqCst)
    }

    pub fn set_current_speed(&self, speed_bps: i64) {
        self.current_speed.store(speed_bps, Ordering::SeqCst);
    }

    /// 对应 `SingleDownloadController` 经由 `ManagedThrottledConnectionHandler` 上报的已传输字节。
    pub fn add_traffic(&self, bytes: i64) {
        if bytes > 0 {
            self.traffic.fetch_add(bytes, Ordering::SeqCst);
        }
    }

    pub fn get_traffic(&self) -> i64 {
        self.traffic.load(Ordering::SeqCst)
    }

    pub fn get_throttle_limit(&self) -> i32 {
        self.throttle_limit.load(Ordering::SeqCst)
    }

    pub fn get_link_status(&self) -> LinkStatus {
        self.link_status.lock().unwrap().clone()
    }

    pub fn set_link_status(&self, status: LinkStatus) {
        *self.link_status.lock().unwrap() = status;
    }

    pub fn get_hash_result(&self) -> Option<HashResult> {
        self.hash_result.lock().unwrap().clone()
    }

    pub fn set_hash_result(&self, result: Option<HashResult>) {
        *self.hash_result.lock().unwrap() = result;
    }

    pub fn get_used_proxy(&self) -> Option<String> {
        self.used_proxy.lock().unwrap().clone()
    }

    pub fn set_used_proxy(&self, proxy: Option<&str>) {
        *self.used_proxy.lock().unwrap() = proxy.map(str::to_string);
    }

    pub fn add_task(&self, task: impl Into<String>) {
        self.tasks.lock().unwrap().push(task.into());
    }

    pub fn get_tasks(&self) -> Vec<String> {
        self.tasks.lock().unwrap().clone()
    }

    pub fn add_job_after_detach(&self, job: impl Into<String>) {
        self.jobs_after_detach.lock().unwrap().push(job.into());
    }

    pub fn get_jobs_after_detach(&self) -> Vec<String> {
        self.jobs_after_detach.lock().unwrap().clone()
    }

    /// 对应 `SingleDownloadController.download()` 的主体闭包封装：执行前记录开始时间与
    /// 已下载字节，执行后清理处理插件、标记 finished，并构造 `SingleDownloadReturnState`。
    /// `runner` 返回 `Ok(bytes_loaded)` 或 `Err(DownloadThrowable)`。
    pub fn download_with<F>(
        &self,
        link: &DownloadLink,
        latest_plugin_host: Option<&str>,
        runner: F,
    ) -> SingleDownloadReturnState
    where
        F: FnOnce(&SingleDownloadController, &DownloadLink) -> Result<i64, DownloadThrowable>,
    {
        let started_at = current_time_millis();
        *self.start_timestamp.lock().unwrap() = started_at;
        let size_before = link.get_download_current();
        *self.size_before.lock().unwrap() = size_before;
        if let Some(host) = latest_plugin_host {
            self.set_processing_plugin(Some(host));
        }
        let outcome = runner(self, link);
        let latest_plugin = self
            .finalize_processing_plugin()
            .or_else(|| latest_plugin_host.map(str::to_string));
        let (throwable, bytes_loaded) = match outcome {
            Ok(bytes) => {
                *self.link_status.lock().unwrap() = LinkStatus::new(link_status::FINISHED);
                (None, bytes)
            }
            Err(error) => {
                if error == DownloadThrowable::Interrupted && self.is_aborting() {
                    let mut status = self.link_status.lock().unwrap();
                    status.status = link_status::ERROR_RETRY;
                    status.error_message = Some("Download aborted".to_string());
                    status.value = -1;
                } else {
                    match &error {
                        DownloadThrowable::Plugin(exception) => {
                            *self.link_status.lock().unwrap() = exception.link_status.clone();
                        }
                        DownloadThrowable::SkipReason(_)
                        | DownloadThrowable::ConditionalSkip(_) => {
                            let mut status = self.link_status.lock().unwrap();
                            status.status = link_status::ERROR_RETRY;
                            status.error_message = error.message();
                        }
                        _ => {
                            let mut status = self.link_status.lock().unwrap();
                            status.status = link_status::ERROR_PLUGIN_DEFECT;
                            status.error_message = error.message();
                        }
                    }
                }
                (Some(error), link.get_download_current().max(size_before))
            }
        };
        self.finished.store(true, Ordering::SeqCst);
        SingleDownloadReturnState::new(
            self.id,
            self.candidate.clone(),
            self.link_id,
            throwable,
            latest_plugin,
            self.get_link_status(),
            self.get_hash_result(),
            self.is_aborting(),
            size_before,
            bytes_loaded.max(size_before),
            started_at,
            self.is_resumed(),
        )
    }
}

impl ThrottledConnection for SingleDownloadController {
    /// 对应 `ThrottledConnection.transfered()`（上游拼写保留）。
    fn transfered(&self) -> i64 {
        self.get_traffic()
    }

    /// 对应 `ThrottledConnection.setLimit(int)`：保存管理器分配的每连接限速字节/秒。
    fn set_limit(&self, limit: i32) {
        self.throttle_limit.store(limit, Ordering::SeqCst);
    }

    fn get_speed_value_seconds(&self) -> i64 {
        self.get_current_speed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::UNKNOWN_FILE_NAME;

    #[test]
    fn session_filename_and_file_output_match_upstream() {
        let link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        let expected =
            |dir: &str, name: &str| Path::new(dir).join(name).to_string_lossy().into_owned();
        let mut link = link;
        let mut session = SingleDownloadSession::new();
        session.set_session_download_directory(Some("/session"));
        assert_eq!(session.get_session_download_directory(), Some("/session"));
        assert_eq!(session.get_session_download_filename(), None);

        // 无会话名：getName(ignoreUnsafe, true) 忽略 forced；
        // ignoreUnsafe=true 且无 final -> null。
        assert!(link.set_forced_file_name(Some("forced;1.mp4")));
        assert!(link.set_internal_tmp_filename(Some("custom.tmp")));
        assert_eq!(
            session.get_file_output(&link, false, false),
            Some(expected("/session", "custom.tmp"))
        );
        assert!(link.set_internal_tmp_filename_append(Some(".part")));
        assert_eq!(
            session.get_file_output(&link, false, true),
            Some(expected("/session", "clip.mp4"))
        );
        assert_eq!(session.get_file_output(&link, true, false), None);

        // 设置 final 名后 ignoreUnsafe 也可返回；临时名+append 规则仍生效。
        link.set_final_file_name("final.mp4");
        assert_eq!(
            session.get_file_output(&link, true, true),
            Some(expected("/session", "final.mp4"))
        );
        assert_eq!(
            session.get_file_output(&link, true, false),
            Some(expected("/session", "custom.tmp.part"))
        );

        // 会话文件名非空时完全优先，且 rejectUnsafe 仍使用会话名。
        assert!(session.set_session_download_filename(Some("session.mp4")));
        assert_eq!(
            session.get_file_output(&link, true, true),
            Some(expected("/session", "session.mp4"))
        );
        assert!(!session.set_session_download_filename(Some("session.mp4")));
        assert_eq!(session.get_session_download_filename(), Some("session.mp4"));

        // 空会话名回退 getName；目录为空/None 时等价相对路径。
        assert!(session.set_session_download_filename(Some("")));
        session.set_session_download_directory(None);
        assert_eq!(
            session.get_file_output(&link, false, true),
            Some("final.mp4".to_string())
        );
        assert_eq!(
            link.get_name_opt_with(true, true),
            Some("final.mp4".to_string())
        );
        let bare = DownloadLink::new("", "https://example.com/", "example.com");
        assert_eq!(bare.get_name_opt_with(true, false), None);
        assert_eq!(bare.get_name_with(true, false), UNKNOWN_FILE_NAME);
        assert_eq!(bare.get_file_output("/downloads", true, false), None);
    }

    #[test]
    fn controller_abort_and_download_return_state_follow_upstream() {
        let session = Arc::new(DownloadSession::new());
        let candidate = DownloadLinkCandidate::new(Some(42), false);
        let controller =
            SingleDownloadController::new(candidate.clone(), session.clone(), 42, None, Some("/d"));
        let mut link = DownloadLink::new("a.bin", "https://example.com/a.bin", "example.com");
        link.set_download_current(10);
        assert!(controller.get_session_controller().id > 0);
        assert!(controller.is_active());

        let state = controller.download_with(&link, Some("example.com"), |_, _| Ok(25));
        assert_eq!(state.get_controller_id(), controller.get_id());
        assert_eq!(state.get_download_link_id(), 42);
        assert_eq!(state.get_latest_plugin_host(), Some("example.com"));
        assert!(state.get_link_status().is_finished());
        assert_eq!(state.get_size_before(), 10);
        assert_eq!(state.get_bytes_loaded(), 25);
        assert!(controller.is_finished());
        assert!(controller.get_start_timestamp() > 0);

        let session2 = Arc::new(DownloadSession::new());
        let controller2 = SingleDownloadController::new(
            DownloadLinkCandidate::new(Some(43), true),
            session2,
            43,
            None,
            None,
        );
        controller2.abort();
        assert!(controller2.is_aborting());
        assert!(!controller2.is_active());
        assert_eq!(
            controller2.get_link_status().status,
            link_status::ERROR_RETRY
        );
        let state =
            controller2.download_with(&link, None, |_, _| Err(DownloadThrowable::Interrupted));
        assert!(state.is_aborting());
        assert!(matches!(
            state.get_caught_throwable(),
            Some(DownloadThrowable::Interrupted)
        ));
        assert_eq!(state.get_link_status().status, link_status::ERROR_RETRY);
        assert_eq!(controller2.get_processing_plugin(), None);

        let session3 = Arc::new(DownloadSession::new());
        let controller3 = SingleDownloadController::new(
            DownloadLinkCandidate::new(Some(44), false),
            session3,
            44,
            None,
            None,
        );
        controller3.add_job_after_detach("refresh");
        controller3.add_task("plugin task");
        assert_eq!(controller3.get_jobs_after_detach(), vec!["refresh"]);
        assert_eq!(controller3.get_tasks(), vec!["plugin task"]);
        let err = PluginException::with_message(link_status::ERROR_TEMPORARILY_UNAVAILABLE, "busy");
        let state = controller3.download_with(&link, Some("example.com"), |_, _| {
            Err(DownloadThrowable::Plugin(err.clone()))
        });
        assert_eq!(
            state.get_link_status().status,
            link_status::ERROR_TEMPORARILY_UNAVAILABLE
        );
        assert_eq!(state.get_latest_plugin_host(), Some("example.com"));
        assert!(!controller3.is_active());
    }

    #[test]
    fn download_throwable_classifies_offline_and_messages() {
        assert!(DownloadThrowable::NoInternetConnection.forces_offline());
        assert!(DownloadThrowable::UnknownHost("x".into()).forces_offline());
        assert!(DownloadThrowable::NoGatewayException.forces_offline());
        assert!(!DownloadThrowable::SocketTimeout("x".into()).forces_offline());
        assert_eq!(
            DownloadThrowable::BlockedBy("cloudflare".into()).message(),
            Some("cloudflare".to_string())
        );
        assert_eq!(
            DownloadThrowable::other("E", "boom").message(),
            Some("boom".to_string())
        );
    }
}
