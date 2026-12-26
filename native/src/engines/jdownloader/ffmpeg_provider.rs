//! 对应 `org.jdownloader.controlling.ffmpeg.FFmpegProvider` 的会话去重守卫与
//! 安装线程生命周期/进度轮询控制流（纯状态机，线程启动与日志由调用方负责）。

/// `DownloadWatchDog.getSession().getBooleanProperty("FFMPEG_INSTALL_CHECK", false)` 键。
pub const FFMPEG_INSTALL_CHECK: &str = "FFMPEG_INSTALL_CHECK";

/// 下载会话中的 FFmpeg 安装检查标记，等价于 session 布尔属性。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FfmpegInstallSession {
    pub ffmpeg_install_check: bool,
}

impl FfmpegInstallSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// `getBooleanProperty(FFMPEG_INSTALL_CHECK, false)` 的读取语义。
    pub fn is_install_check_done(&self) -> bool {
        self.ffmpeg_install_check
    }

    /// 在 `synchronized (LOCK)` 内执行的“每会话只询问一次”检查：
    /// 首次调用置位并返回 `true`（允许继续），后续调用返回 `false`（直接返回）。
    pub fn enter_once(&mut self) -> bool {
        if self.ffmpeg_install_check {
            false
        } else {
            self.ffmpeg_install_check = true;
            true
        }
    }
}

/// `install` 进入同步块后的分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FfmpegInstallDecision {
    /// 本会话已检查过，直接返回。
    AlreadyCheckedInSession,
    /// 尚无存活线程：`new FFMpegInstallThread(this, task); installThread = thread; thread.start();`
    StartedInstallThread,
    /// 复用现有存活线程。
    JoinedRunningInstallThread,
}

/// `FFmpegProvider` 中共享 `installThread` 槽（`volatile FFMpegInstallThread installThread`）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FfmpegInstallThreadSlot {
    alive: bool,
    progress: i64,
}

impl FfmpegInstallThreadSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_alive(&self) -> bool {
        self.alive
    }

    pub fn progress(&self) -> i64 {
        self.progress
    }

    /// 模拟 `FFMpegInstallThread` 运行期间的进度更新。
    pub fn set_progress(&mut self, progress: i64) {
        self.progress = progress;
    }

    /// 模拟安装线程结束（`thread.isAlive() == false`）。
    pub fn finish(&mut self) {
        self.alive = false;
    }
}

/// 对应 `FFmpegProvider` 的 `install(FFMpegInstallProgress progress, String task)` 外层控制流。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FfmpegProvider {
    install_thread: Option<FfmpegInstallThreadSlot>,
}

impl FfmpegProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn install_thread(&self) -> Option<&FfmpegInstallThreadSlot> {
        self.install_thread.as_ref()
    }

    /// 在锁内完成“会话去重 → 按需创建/启动线程 → 记录 installThread”步骤；
    /// 进度轮询由 [`Self::poll_progress`] 按上游 while 循环逐步执行。
    pub fn begin_install(&mut self, session: &mut FfmpegInstallSession) -> FfmpegInstallDecision {
        if !session.enter_once() {
            return FfmpegInstallDecision::AlreadyCheckedInSession;
        }
        if self
            .install_thread
            .as_ref()
            .is_none_or(|thread| !thread.is_alive())
        {
            self.install_thread = Some(FfmpegInstallThreadSlot {
                alive: true,
                progress: 0,
            });
            FfmpegInstallDecision::StartedInstallThread
        } else {
            FfmpegInstallDecision::JoinedRunningInstallThread
        }
    }

    /// while(true) 的一次轮询：线程存活时调用 `progress.updateValues(thread.getProgress(), 100)`
    /// 并返回 `true`（调用方随后 `Thread.sleep(1000)`）；线程结束返回 `false` 并退出循环。
    pub fn poll_progress(&self, progress: Option<&mut dyn FnMut(i64, i64)>) -> bool {
        let Some(thread) = self.install_thread.as_ref() else {
            return false;
        };
        if !thread.is_alive() {
            return false;
        }
        if let Some(callback) = progress {
            callback(thread.progress, 100);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_session_guard_shared_thread_and_progress_poll_match_upstream() {
        let mut provider = FfmpegProvider::new();
        let mut session = FfmpegInstallSession::new();
        assert!(!session.is_install_check_done());

        assert_eq!(
            provider.begin_install(&mut session),
            FfmpegInstallDecision::StartedInstallThread
        );
        assert!(session.is_install_check_done());
        let first = provider.install_thread().unwrap().clone();
        assert!(first.is_alive());
        assert_eq!(first.progress(), 0);

        // 同一会话第二次直接返回，不重启/不复用。
        assert_eq!(
            provider.begin_install(&mut session),
            FfmpegInstallDecision::AlreadyCheckedInSession
        );

        provider.install_thread.as_mut().unwrap().set_progress(42);
        let mut updates = Vec::new();
        let mut callback = |value: i64, max: i64| updates.push((value, max));
        assert!(provider.poll_progress(Some(&mut callback)));
        assert_eq!(updates, vec![(42, 100)]);
        // 无回调时仍继续轮询。
        assert!(provider.poll_progress(None));

        // 另一会话进入时发现存活线程：只复用，不替换。
        let mut other_session = FfmpegInstallSession::new();
        assert_eq!(
            provider.begin_install(&mut other_session),
            FfmpegInstallDecision::JoinedRunningInstallThread
        );
        assert_eq!(provider.install_thread().unwrap().progress(), 42);

        // 线程结束后轮询退出且不再更新进度；新会话会重新起线程。
        provider.install_thread.as_mut().unwrap().finish();
        let mut called = false;
        let mut callback = |_value: i64, _max: i64| called = true;
        assert!(!provider.poll_progress(Some(&mut callback)));
        assert!(!called);

        let mut third_session = FfmpegInstallSession::new();
        assert_eq!(
            provider.begin_install(&mut third_session),
            FfmpegInstallDecision::StartedInstallThread
        );
        assert_eq!(provider.install_thread().unwrap().progress(), 0);
        assert_eq!(FFMPEG_INSTALL_CHECK, "FFMPEG_INSTALL_CHECK");
    }
}
