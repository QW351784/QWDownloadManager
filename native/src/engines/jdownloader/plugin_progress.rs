//! 逐行移植自 JDownloader 2 `src/jd/plugins/PluginProgress.java`、
//! `src/org/jdownloader/plugins/PluginTaskID.java`、`DownloadPluginProgress.java`、
//! `HashCheckPluginProgress.java` 与 `SleepPluginProgress.java`。
//! 上游 Copyright (C) 2008 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//!
//! 未移植部分：Swing `Icon`/`Color` 绘制、`DownloadPluginProgress.getIcon` 的多主机账号图标、
//! `DownloadInterface`/`Downloadable` 的完整执行层对象（以 `PluginDownloadStatus` 适配器接入）。

use std::any::Any;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use super::formatter::format_seconds;
use super::hash::HashType;
use super::time_formatter::format_milli_seconds;

/// 对应 `org.jdownloader.plugins.PluginTaskID`（顺序与上游一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PluginTaskID {
    Captcha,
    Download,
    Extraction,
    FfmpegInstallation,
    PhantomjsInstallation,
    Ffmpeg,
    FlvFixer,
    Hash,
    Wait,
    Decrypting,
    Convert,
    Plugin,
    UserIo,
    MoveFile,
    WaitCaptchaSlot,
}

impl PluginTaskID {
    pub const ALL: [PluginTaskID; 15] = [
        PluginTaskID::Captcha,
        PluginTaskID::Download,
        PluginTaskID::Extraction,
        PluginTaskID::FfmpegInstallation,
        PluginTaskID::PhantomjsInstallation,
        PluginTaskID::Ffmpeg,
        PluginTaskID::FlvFixer,
        PluginTaskID::Hash,
        PluginTaskID::Wait,
        PluginTaskID::Decrypting,
        PluginTaskID::Convert,
        PluginTaskID::Plugin,
        PluginTaskID::UserIo,
        PluginTaskID::MoveFile,
        PluginTaskID::WaitCaptchaSlot,
    ];

    /// 对应 Java `Enum.name()`。
    pub fn name(self) -> &'static str {
        match self {
            PluginTaskID::Captcha => "CAPTCHA",
            PluginTaskID::Download => "DOWNLOAD",
            PluginTaskID::Extraction => "EXTRACTION",
            PluginTaskID::FfmpegInstallation => "FFMPEG_INSTALLATION",
            PluginTaskID::PhantomjsInstallation => "PHANTOMJS_INSTALLATION",
            PluginTaskID::Ffmpeg => "FFMPEG",
            PluginTaskID::FlvFixer => "FLV_FIXER",
            PluginTaskID::Hash => "HASH",
            PluginTaskID::Wait => "WAIT",
            PluginTaskID::Decrypting => "DECRYPTING",
            PluginTaskID::Convert => "CONVERT",
            PluginTaskID::Plugin => "PLUGIN",
            PluginTaskID::UserIo => "USERIO",
            PluginTaskID::MoveFile => "MOVE_FILE",
            PluginTaskID::WaitCaptchaSlot => "WAIT_CAPTCHA_SLOT",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|id| id.name() == name)
    }
}

impl fmt::Display for PluginTaskID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// 对应 `PluginProgress.getMessage(Object requestor)` 中使用的请求方类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PluginProgressRequestor {
    /// `ETAColumn`。
    EtaColumn,
    /// `TaskColumn`。
    TaskColumn,
    /// `Helper.REQUESTOR`。
    Helper,
    /// `FilePackageView`。
    FilePackageView,
    /// `PluginProgressTask`。
    PluginProgressTask,
    /// `DownloadsAPIV2Impl`。
    DownloadsApiV2,
    /// `DownloadControllerEventPublisher`。
    DownloadControllerEventPublisher,
    /// `ChannelCollector`。
    ChannelCollector,
    /// `ProgressColumn`。
    ProgressColumn,
    /// 其它未建模请求方。
    Other,
}

/// `PluginProgress` 中与本项目执行层衔接的 `DownloadInterface`/`Downloadable` 视图。
pub trait PluginDownloadStatus: Send + Sync {
    /// `DownloadInterface.getTotalLinkBytesLoadedLive()`。
    fn total_link_bytes_loaded_live(&self) -> i64;
    /// `Downloadable.getKnownDownloadSize()`。
    fn known_download_size(&self) -> i64;
    /// `DownloadInterface.getManagedConnetionHandler().getSpeed()`。
    fn speed(&self) -> i64;
    /// `DownloadInterface.getStartTimeStamp()`。
    fn start_timestamp(&self) -> i64;
}

pub(crate) fn now_millis_for_progress() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 对应 `PluginProgress` 的公共字段（volatile long 用原子量，其余用锁）。
pub struct PluginProgressBase {
    total: AtomicI64,
    current: AtomicI64,
    eta: AtomicI64,
    started_timestamp: i64,
    display_in_progress_column_enabled: AtomicBool,
    color: Mutex<Option<u32>>,
    icon: Mutex<Option<String>>,
    progress_source: Mutex<Option<Arc<dyn Any + Send + Sync>>>,
}

impl PluginProgressBase {
    pub fn new(current: i64, total: i64, color: Option<u32>) -> Self {
        Self {
            total: AtomicI64::new(total),
            current: AtomicI64::new(current),
            eta: AtomicI64::new(-1),
            started_timestamp: now_millis_for_progress(),
            display_in_progress_column_enabled: AtomicBool::new(true),
            color: Mutex::new(color),
            icon: Mutex::new(None),
            progress_source: Mutex::new(None),
        }
    }

    pub fn get_current(&self) -> i64 {
        self.current.load(Ordering::SeqCst)
    }

    pub fn set_current(&self, current: i64) {
        self.current.store(current, Ordering::SeqCst);
    }

    pub fn get_total(&self) -> i64 {
        self.total.load(Ordering::SeqCst)
    }

    pub fn set_total(&self, total: i64) {
        self.total.store(total, Ordering::SeqCst);
    }

    pub fn get_eta(&self) -> i64 {
        self.eta.load(Ordering::SeqCst)
    }

    pub fn set_eta(&self, eta: i64) {
        self.eta.store(eta, Ordering::SeqCst);
    }

    pub fn get_started(&self) -> i64 {
        self.started_timestamp
    }

    pub fn get_color(&self) -> Option<u32> {
        *self.color.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_color(&self, color: Option<u32>) {
        *self.color.lock().unwrap_or_else(|e| e.into_inner()) = color;
    }

    pub fn get_icon_key(&self) -> Option<String> {
        self.icon.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_icon_key(&self, icon: Option<impl Into<String>>) {
        *self.icon.lock().unwrap_or_else(|e| e.into_inner()) = icon.map(Into::into);
    }

    pub fn get_progress_source(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.progress_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_progress_source(&self, source: Option<Arc<dyn Any + Send + Sync>>) {
        *self
            .progress_source
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = source;
    }

    pub fn is_display_in_progress_column_enabled(&self) -> bool {
        self.display_in_progress_column_enabled
            .load(Ordering::SeqCst)
    }

    pub fn set_display_in_progress_column_enabled(&self, enabled: bool) {
        self.display_in_progress_column_enabled
            .store(enabled, Ordering::SeqCst);
    }
}

/// 对应 `jd.plugins.PluginProgress` 抽象类：默认读写公共字段，子类按上游覆写。
pub trait PluginProgress: Send + Sync {
    fn base(&self) -> &PluginProgressBase;

    fn get_message(&self, requestor: PluginProgressRequestor) -> Option<String>;

    fn get_id(&self) -> PluginTaskID;

    fn get_current(&self) -> i64 {
        self.base().get_current()
    }

    fn get_total(&self) -> i64 {
        self.base().get_total()
    }

    /// 对应 `PluginProgress.getPercent()`：`Math.round(current*10000.0/total)/100.0`。
    fn get_percent(&self) -> f64 {
        let rounded =
            ((self.get_current() as f64 * 10000.0) / self.get_total() as f64).round() as i64;
        rounded as f64 / 100.0
    }

    fn get_eta(&self) -> i64 {
        self.base().get_eta()
    }

    fn set_eta(&self, eta: i64) {
        self.base().set_eta(eta);
    }

    fn set_current(&self, current: i64) {
        self.base().set_current(current);
    }

    fn set_total(&self, total: i64) {
        self.base().set_total(total);
    }

    fn get_started(&self) -> i64 {
        self.base().get_started()
    }

    /// 对应 `PluginProgress.updateValues(current, total)`：直接写字段（跳过子类
    /// `setCurrent` 覆写），按运行时间计算速度与 ETA。
    fn update_values(&self, current: i64, total: i64) {
        self.base().set_current(current);
        self.base().set_total(total);
        let runtime = now_millis_for_progress() - self.base().get_started();
        if runtime > 0 {
            let speed = current as f64 / runtime as f64;
            if speed > 0.0 {
                self.base()
                    .set_eta(((total - current) as f64 / speed) as i64);
            } else {
                self.base().set_eta(-1);
            }
        }
    }

    /// 对应 `PluginProgress.getIcon(requestor)`：ETA 列不显示图标，其它请求方返回已设图标键。
    fn get_icon(&self, requestor: PluginProgressRequestor) -> Option<String> {
        if requestor == PluginProgressRequestor::EtaColumn {
            None
        } else {
            self.base().get_icon_key()
        }
    }

    fn set_icon(&self, icon: Option<&str>) {
        self.base().set_icon_key(icon);
    }

    fn get_progress_source(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.base().get_progress_source()
    }

    fn set_progress_source(&self, source: Option<Arc<dyn Any + Send + Sync>>) {
        self.base().set_progress_source(source);
    }

    fn abort(&self) {}

    fn is_display_in_progress_column_enabled(&self) -> bool {
        self.base().is_display_in_progress_column_enabled()
    }

    fn set_display_in_progress_column_enabled(&self, enabled: bool) {
        self.base().set_display_in_progress_column_enabled(enabled);
    }
}

/// 对应 `org.jdownloader.plugins.DownloadPluginProgress`。
pub struct DownloadPluginProgress {
    base: PluginProgressBase,
    status: Arc<dyn PluginDownloadStatus>,
    start_time_stamp: i64,
}

impl DownloadPluginProgress {
    const UNKNOWN_FILE_SIZE: &'static str = "Unknown file size \u{221E}";
    const NORMAL: &'static str = "Download";

    pub fn new(status: Arc<dyn PluginDownloadStatus>, color: Option<u32>) -> Self {
        let start_time_stamp = status.start_timestamp();
        let base = PluginProgressBase::new(0, 0, color);
        base.set_icon_key(Some("download"));
        Self {
            base,
            status,
            start_time_stamp,
        }
    }

    pub fn get_duration(&self) -> i64 {
        now_millis_for_progress() - self.start_time_stamp
    }

    pub fn get_speed(&self) -> i64 {
        self.status.speed()
    }
}

impl PluginProgress for DownloadPluginProgress {
    fn base(&self) -> &PluginProgressBase {
        &self.base
    }

    fn get_current(&self) -> i64 {
        self.status.total_link_bytes_loaded_live()
    }

    fn get_total(&self) -> i64 {
        self.status.known_download_size()
    }

    fn get_eta(&self) -> i64 {
        let speed = self.get_speed();
        if speed > 0 {
            let remaining_bytes = self.get_total() - self.get_current();
            if remaining_bytes > 0 {
                return remaining_bytes / speed;
            }
        }
        -1
    }

    fn get_message(&self, requestor: PluginProgressRequestor) -> Option<String> {
        if matches!(
            requestor,
            PluginProgressRequestor::TaskColumn
                | PluginProgressRequestor::Helper
                | PluginProgressRequestor::FilePackageView
                | PluginProgressRequestor::PluginProgressTask
                | PluginProgressRequestor::DownloadsApiV2
                | PluginProgressRequestor::DownloadControllerEventPublisher
                | PluginProgressRequestor::ChannelCollector
        ) {
            return Some(Self::NORMAL.to_string());
        }
        let total = self.get_total();
        if total < 0 {
            return Some(Self::UNKNOWN_FILE_SIZE.to_string());
        }
        let eta = self.get_eta();
        if eta > 0 {
            return Some(format_seconds(eta));
        }
        None
    }

    fn get_id(&self) -> PluginTaskID {
        PluginTaskID::Download
    }
}

/// 对应 `org.jdownloader.controlling.ffmpeg.FFMpegProgress`：当前/总长固定 0/100、
/// 图标 `logo/ffmpeg`；ETA 列与进度列不显示消息，其余请求方返回 `Merging...`。
pub struct FfmpegProgress {
    base: PluginProgressBase,
}

impl FfmpegProgress {
    pub const DEFAULT_MESSAGE: &'static str = "Merging...";

    pub fn new() -> Self {
        let base = PluginProgressBase::new(0, 100, None);
        base.set_icon_key(Some("logo/ffmpeg"));
        Self { base }
    }
}

impl Default for FfmpegProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginProgress for FfmpegProgress {
    fn base(&self) -> &PluginProgressBase {
        &self.base
    }

    fn get_id(&self) -> PluginTaskID {
        PluginTaskID::Ffmpeg
    }

    fn get_message(&self, requestor: PluginProgressRequestor) -> Option<String> {
        if matches!(
            requestor,
            PluginProgressRequestor::EtaColumn | PluginProgressRequestor::ProgressColumn
        ) {
            return None;
        }
        Some(Self::DEFAULT_MESSAGE.to_string())
    }
}

/// 对应 `org.jdownloader.plugins.HashCheckPluginProgress`。
pub struct HashCheckPluginProgress {
    base: PluginProgressBase,
    message: String,
    last_current: AtomicI64,
    start_time_stamp: AtomicI64,
    hash_type: Option<HashType>,
}

impl HashCheckPluginProgress {
    pub fn new(file: Option<&Path>, color: Option<u32>, hash_type: Option<HashType>) -> Self {
        let total = match file {
            Some(path) => std::fs::metadata(path)
                .map(|metadata| metadata.len() as i64)
                .unwrap_or(0),
            None => 1,
        };
        let base = PluginProgressBase::new(0, total, color);
        base.set_icon_key(Some("hashsum"));
        let message = match hash_type {
            Some(hash_type) => format!("[{}] CRC running", hash_type),
            None => "Waiting for Hashcheck".to_string(),
        };
        Self {
            base,
            message,
            last_current: AtomicI64::new(-1),
            start_time_stamp: AtomicI64::new(-1),
            hash_type,
        }
    }

    pub fn hash_type(&self) -> Option<HashType> {
        self.hash_type
    }
}

impl PluginProgress for HashCheckPluginProgress {
    fn base(&self) -> &PluginProgressBase {
        &self.base
    }

    fn get_id(&self) -> PluginTaskID {
        PluginTaskID::Hash
    }

    fn get_message(&self, requestor: PluginProgressRequestor) -> Option<String> {
        if requestor == PluginProgressRequestor::EtaColumn {
            if self.hash_type.is_some() {
                let eta = self.get_eta();
                if eta >= 0 {
                    return Some(format_milli_seconds(eta, 0));
                }
            }
            return Some(String::new());
        }
        Some(self.message.clone())
    }

    fn set_current(&self, current: i64) {
        self.base.set_current(current);
        let last_current = self.last_current.load(Ordering::SeqCst);
        if last_current == -1 || last_current > current {
            self.last_current.store(current, Ordering::SeqCst);
            self.start_time_stamp
                .store(now_millis_for_progress(), Ordering::SeqCst);
            self.set_eta(-1);
            return;
        }
        let current_time_difference =
            now_millis_for_progress() - self.start_time_stamp.load(Ordering::SeqCst);
        if current_time_difference <= 0 {
            return;
        }
        let speed = current.wrapping_mul(10000) / current_time_difference;
        if speed == 0 {
            return;
        }
        let total = self.get_total();
        let eta = total.wrapping_sub(current).wrapping_mul(10000) / speed;
        self.set_eta(eta);
    }
}

/// 对应 `org.jdownloader.plugins.SleepPluginProgress`。
pub struct SleepPluginProgress {
    base: PluginProgressBase,
    message: Option<String>,
    plugin_message: Mutex<Option<String>>,
}

impl SleepPluginProgress {
    pub fn new(total: i64, message: Option<&str>) -> Self {
        let base = PluginProgressBase::new(0, total, None);
        base.set_icon_key(Some("wait"));
        let message = message.filter(|text| !text.is_empty()).map(str::to_string);
        Self {
            base,
            message,
            plugin_message: Mutex::new(None),
        }
    }
}

impl PluginProgress for SleepPluginProgress {
    fn base(&self) -> &PluginProgressBase {
        &self.base
    }

    fn get_id(&self) -> PluginTaskID {
        PluginTaskID::Wait
    }

    fn get_message(&self, _requestor: PluginProgressRequestor) -> Option<String> {
        if let Some(message) = &self.message {
            return Some(message.clone());
        }
        self.plugin_message
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_current(&self, current: i64) {
        let mut plugin_message = self
            .plugin_message
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if current > 0 {
            *plugin_message = Some(format!("Wait {}", format_seconds(current / 1000)));
        } else {
            *plugin_message = None;
        }
        drop(plugin_message);
        self.base.set_current(current);
    }
}

/// `DownloadLink.pluginProgress` 中的条目；按上游 `Object.equals`（身份相等）比较。
#[derive(Clone)]
pub struct PluginProgressRef(Arc<dyn PluginProgress>);

impl PluginProgressRef {
    pub fn new(progress: Arc<dyn PluginProgress>) -> Self {
        Self(progress)
    }

    pub fn from_progress<P: PluginProgress + 'static>(progress: P) -> Self {
        Self(Arc::new(progress))
    }

    pub fn as_arc(&self) -> &Arc<dyn PluginProgress> {
        &self.0
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl fmt::Debug for PluginProgressRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PluginProgress({})", self.0.get_id().name())
    }
}

impl PartialEq for PluginProgressRef {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other)
    }
}

impl Eq for PluginProgressRef {}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockStatus {
        current: AtomicI64,
        total: AtomicI64,
        speed: AtomicI64,
        started: i64,
    }

    impl PluginDownloadStatus for MockStatus {
        fn total_link_bytes_loaded_live(&self) -> i64 {
            self.current.load(Ordering::SeqCst)
        }

        fn known_download_size(&self) -> i64 {
            self.total.load(Ordering::SeqCst)
        }

        fn speed(&self) -> i64 {
            self.speed.load(Ordering::SeqCst)
        }

        fn start_timestamp(&self) -> i64 {
            self.started
        }
    }

    #[test]
    fn plugin_task_ids_match_upstream_order_and_names() {
        let names: Vec<&str> = PluginTaskID::ALL.iter().map(|id| id.name()).collect();
        assert_eq!(
            names,
            vec![
                "CAPTCHA",
                "DOWNLOAD",
                "EXTRACTION",
                "FFMPEG_INSTALLATION",
                "PHANTOMJS_INSTALLATION",
                "FFMPEG",
                "FLV_FIXER",
                "HASH",
                "WAIT",
                "DECRYPTING",
                "CONVERT",
                "PLUGIN",
                "USERIO",
                "MOVE_FILE",
                "WAIT_CAPTCHA_SLOT",
            ]
        );
        assert_eq!(PluginTaskID::from_name("HASH"), Some(PluginTaskID::Hash));
        assert_eq!(PluginTaskID::from_name("hash"), None);
    }

    #[test]
    fn base_progress_percent_eta_and_display_flag() {
        let base = PluginProgressBase::new(25, 100, Some(0xFF0000));
        assert_eq!(base.get_current(), 25);
        assert_eq!(base.get_total(), 100);
        assert_eq!(base.get_eta(), -1);
        assert_eq!(base.get_color(), Some(0xFF0000));
        assert!(base.get_started() > 0);
        assert!(base.is_display_in_progress_column_enabled());
        base.set_display_in_progress_column_enabled(false);
        assert!(!base.is_display_in_progress_column_enabled());
        base.set_progress_source(Some(Arc::new(7_i32)));
        assert!(base.get_progress_source().is_some());

        let sleep = SleepPluginProgress::new(1000, Some("waiting"));
        sleep.set_current(250);
        assert_eq!(sleep.get_current(), 250);
        assert_eq!(sleep.get_total(), 1000);
        assert_eq!(sleep.get_percent(), 25.0);
        assert_eq!(sleep.get_id(), PluginTaskID::Wait);
        assert_eq!(sleep.base().get_icon_key().as_deref(), Some("wait"));
        // updateValues 直接写 base 字段，不触发 Sleep 的 setCurrent 文案逻辑。
        sleep.update_values(400, 1000);
        assert_eq!(sleep.get_current(), 400);
        assert_eq!(
            sleep.get_message(PluginProgressRequestor::Other).as_deref(),
            Some("waiting")
        );
        // getPercent 对 0 总长按 Java double 除零后 Math.round 的语义返回 0。
        let zero = SleepPluginProgress::new(0, None);
        assert_eq!(zero.get_percent(), 0.0);
    }

    #[test]
    fn download_plugin_progress_messages_and_eta_follow_upstream() {
        let status = Arc::new(MockStatus {
            current: AtomicI64::new(400),
            total: AtomicI64::new(1000),
            speed: AtomicI64::new(100),
            started: now_millis_for_progress() - 50,
        });
        let progress = DownloadPluginProgress::new(status.clone(), Some(1));
        assert_eq!(progress.get_id(), PluginTaskID::Download);
        assert_eq!(progress.get_current(), 400);
        assert_eq!(progress.get_total(), 1000);
        assert_eq!(progress.get_eta(), 6);
        assert_eq!(progress.get_speed(), 100);
        assert!(progress.get_duration() >= 50);
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::TaskColumn)
                .as_deref(),
            Some("Download")
        );
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::Other)
                .as_deref(),
            Some("6s")
        );
        assert_eq!(progress.get_icon(PluginProgressRequestor::EtaColumn), None);
        assert_eq!(
            progress.get_icon(PluginProgressRequestor::Other).as_deref(),
            Some("download")
        );

        status.total.store(-1, Ordering::SeqCst);
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::Other)
                .as_deref(),
            Some("Unknown file size \u{221E}")
        );
        status.total.store(5000, Ordering::SeqCst);
        status.current.store(400, Ordering::SeqCst);
        status.speed.store(0, Ordering::SeqCst);
        assert_eq!(progress.get_eta(), -1);
        assert_eq!(progress.get_message(PluginProgressRequestor::Other), None);
    }

    #[test]
    fn hash_check_progress_messages_and_eta_semantics() {
        let progress = HashCheckPluginProgress::new(None, None, Some(HashType::Md5));
        assert_eq!(progress.get_id(), PluginTaskID::Hash);
        assert_eq!(progress.get_total(), 1);
        assert_eq!(progress.get_eta(), -1);
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::Other)
                .as_deref(),
            Some("[MD5] CRC running")
        );
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::EtaColumn)
                .as_deref(),
            Some("")
        );
        // eta 单位为毫秒；ETA 列使用 TimeFormatter.formatMilliSeconds(eta, 0)。
        progress.set_eta(65_000);
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::EtaColumn)
                .as_deref(),
            Some("01m:05s")
        );
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::TaskColumn)
                .as_deref(),
            Some("[MD5] CRC running")
        );
        // 首次 setCurrent 初始化起点并清 ETA；进度回退（小于首个 lastCurrent）也重置起点。
        progress.set_current(0);
        assert_eq!(progress.get_eta(), -1);
        let backward = HashCheckPluginProgress::new(None, None, Some(HashType::Md5));
        backward.set_current(10);
        assert_eq!(backward.get_eta(), -1);
        backward.set_eta(10);
        backward.set_current(5);
        assert_eq!(backward.get_eta(), -1);

        let waiting = HashCheckPluginProgress::new(None, None, None);
        assert_eq!(
            waiting
                .get_message(PluginProgressRequestor::Other)
                .as_deref(),
            Some("Waiting for Hashcheck")
        );
        waiting.set_eta(5_000);
        assert_eq!(
            waiting
                .get_message(PluginProgressRequestor::EtaColumn)
                .as_deref(),
            Some("")
        );
        assert_eq!(waiting.hash_type(), None);
    }

    #[test]
    fn sleep_progress_plugin_message_formatting() {
        let sleep = SleepPluginProgress::new(120_000, None);
        assert_eq!(sleep.get_message(PluginProgressRequestor::Other), None);
        sleep.set_current(65_000);
        assert_eq!(
            sleep.get_message(PluginProgressRequestor::Other).as_deref(),
            Some("Wait 1m:05s")
        );
        sleep.set_current(0);
        assert_eq!(sleep.get_message(PluginProgressRequestor::Other), None);

        let fixed = SleepPluginProgress::new(1000, Some(""));
        assert_eq!(fixed.get_message(PluginProgressRequestor::Other), None);
        fixed.set_current(5000);
        assert_eq!(
            fixed.get_message(PluginProgressRequestor::Other).as_deref(),
            Some("Wait 5s")
        );

        let explicit = SleepPluginProgress::new(1000, Some("Captcha wait"));
        explicit.set_current(5000);
        assert_eq!(
            explicit
                .get_message(PluginProgressRequestor::Other)
                .as_deref(),
            Some("Captcha wait")
        );
    }

    #[test]
    fn ffmpeg_progress_matches_upstream() {
        let progress = FfmpegProgress::new();
        assert_eq!(progress.get_id(), PluginTaskID::Ffmpeg);
        assert_eq!(progress.get_current(), 0);
        assert_eq!(progress.get_total(), 100);
        assert_eq!(progress.get_eta(), -1);
        assert_eq!(progress.get_icon(PluginProgressRequestor::EtaColumn), None);
        assert_eq!(
            progress
                .get_icon(PluginProgressRequestor::ProgressColumn)
                .as_deref(),
            Some("logo/ffmpeg")
        );
        assert_eq!(
            progress.get_icon(PluginProgressRequestor::Other).as_deref(),
            Some("logo/ffmpeg")
        );
        assert_eq!(
            progress.get_message(PluginProgressRequestor::EtaColumn),
            None
        );
        assert_eq!(
            progress.get_message(PluginProgressRequestor::ProgressColumn),
            None
        );
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::TaskColumn)
                .as_deref(),
            Some("Merging...")
        );
    }

    #[test]
    fn progress_ref_equality_is_identity() {
        let first = PluginProgressRef::from_progress(SleepPluginProgress::new(10, None));
        let second = PluginProgressRef::from_progress(SleepPluginProgress::new(10, None));
        let cloned = first.clone();
        assert_eq!(first, cloned);
        assert_ne!(first, second);
        assert!(format!("{first:?}").contains("WAIT"));
    }
}
