//! 逐行移植自 JDownloader 2 `src/jd/plugins/PluginForHost.java` 的连接节流逻辑：
//! `waitForNextStartAllowed(DownloadLink, Account)`（插件开始间隔排队、Waiting 进度条目、
//! 队列位置变化重算等待时间、abort 返回 `ERROR_RETRY`）与
//! `waitForNextConnectionAllowed(DownloadLink)`（连接间隔 50ms、CAS 更新时间戳、abort 中断）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//!
//! 上游依赖的 `WaitingQueueItem` 在本文件按同名模型实现：互斥队列 + 条件变量通知 +
//! `lastStartTimestamp`/`lastConnectionTimestamp` 原子时间戳；时间源与 abort 回调可注入，
//! 便于阻塞执行层与确定性单测接入。未移植：`DownloadLinkController` 的完整等待队列调度
//! （仅在队列成员变化时调用 `notify_all`，由控制器负责入队/移除/重排）。

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::contract::{link_status, DownloadLink, PluginException};
use super::formatter::format_seconds;
use super::plugin_progress::{
    PluginProgress, PluginProgressBase, PluginProgressRef, PluginProgressRequestor, PluginTaskID,
};

/// `PluginForHost.waitForNextStartAllowed` 中的匿名 `PluginProgress`：
/// `PluginTaskID.WAIT`、`ICON_WAIT`、不显示在进度列，`updateValues(current,total)`
/// 在 current > 0 时把消息更新为 `Wait <Formatter.formatSeconds(current / 1000)>`。
pub struct WaitForNextStartProgress {
    base: PluginProgressBase,
    plugin_message: Mutex<Option<String>>,
}

impl WaitForNextStartProgress {
    pub fn new() -> Self {
        let base = PluginProgressBase::new(0, 0, None);
        base.set_icon_key(Some("wait"));
        base.set_display_in_progress_column_enabled(false);
        Self {
            base,
            plugin_message: Mutex::new(None),
        }
    }
}

impl Default for WaitForNextStartProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginProgress for WaitForNextStartProgress {
    fn base(&self) -> &PluginProgressBase {
        &self.base
    }

    fn get_message(&self, _requestor: PluginProgressRequestor) -> Option<String> {
        self.plugin_message
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn get_id(&self) -> PluginTaskID {
        PluginTaskID::Wait
    }

    /// 上游匿名类覆写 `updateValues` 后调用 `super.updateValues(current, total)`：
    /// 先更新等待消息，再写入 current/total 并按运行时间计算速度与 ETA。
    fn update_values(&self, current: i64, total: i64) {
        let mut message = self
            .plugin_message
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if current > 0 {
            *message = Some(format!("Wait {}", format_seconds(current / 1000)));
        } else {
            *message = None;
        }
        drop(message);
        self.base.set_current(current);
        self.base.set_total(total);
        let runtime = super::plugin_progress::now_millis_for_progress() - self.base.get_started();
        if runtime > 0 {
            let speed = current as f64 / runtime as f64;
            if speed > 0.0 {
                self.base.set_eta(((total - current) as f64 / speed) as i64);
            } else {
                self.base.set_eta(-1);
            }
        }
    }
}

/// `waitForNextConnectionAllowed` 的中断结果（对应 Java `InterruptedException`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionWaitError {
    Interrupted(String),
}

/// 对应 JDownloader `WaitingQueueItem` 中与等待/节流相关的状态：
/// 队列成员（用于 `indexOf(downloadLink)`）、条件变量通知、开始/连接时间戳。
pub struct WaitingQueueItem {
    links: Mutex<Vec<i64>>,
    changed: Condvar,
    last_start_timestamp: AtomicI64,
    last_connection_timestamp: AtomicI64,
}

impl WaitingQueueItem {
    pub fn new() -> Self {
        Self {
            links: Mutex::new(Vec::new()),
            changed: Condvar::new(),
            last_start_timestamp: AtomicI64::new(0),
            last_connection_timestamp: AtomicI64::new(0),
        }
    }

    pub fn with_links(link_ids: &[i64]) -> Self {
        let item = Self::new();
        let mut links = item.links.lock().unwrap_or_else(|e| e.into_inner());
        for &id in link_ids {
            if !links.contains(&id) {
                links.push(id);
            }
        }
        drop(links);
        item
    }

    /// 对应 `WaitingQueueItem.add/indexOf`：按加入顺序记录等待链接。
    pub fn enqueue(&self, link_id: i64) -> bool {
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        if links.contains(&link_id) {
            return false;
        }
        links.push(link_id);
        drop(links);
        self.changed.notify_all();
        true
    }

    /// 对应队列重排/移除后的 `notifyAll` 语义。
    pub fn remove(&self, link_id: i64) -> bool {
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        let Some(position) = links.iter().position(|&id| id == link_id) else {
            return false;
        };
        links.remove(position);
        drop(links);
        self.changed.notify_all();
        true
    }

    /// 对应 `WaitingQueueItem.indexOf(DownloadLink)`：不存在返回 -1。
    pub fn index_of(&self, link_id: i64) -> i64 {
        self.links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .position(|&id| id == link_id)
            .map(|index| index as i64)
            .unwrap_or(-1)
    }

    pub fn len(&self) -> usize {
        self.links.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 对应 `WaitingQueueItem.notifyAll()`。
    pub fn notify_all(&self) {
        self.changed.notify_all();
    }

    pub fn last_start_timestamp(&self) -> i64 {
        self.last_start_timestamp.load(Ordering::SeqCst)
    }

    pub fn set_last_start_timestamp(&self, timestamp: i64) {
        self.last_start_timestamp.store(timestamp, Ordering::SeqCst);
    }

    pub fn last_connection_timestamp(&self) -> i64 {
        self.last_connection_timestamp.load(Ordering::SeqCst)
    }

    pub fn set_last_connection_timestamp(&self, timestamp: i64) {
        self.last_connection_timestamp
            .store(timestamp, Ordering::SeqCst);
    }

    /// 对应 `queueItem.wait(timeout)`：等待队列变更或超时。
    fn wait_millis<'a>(
        &self,
        guard: std::sync::MutexGuard<'a, Vec<i64>>,
        millis: i64,
    ) -> std::sync::MutexGuard<'a, Vec<i64>> {
        let timeout = Duration::from_millis(millis.max(0) as u64);
        self.changed
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    /// 逐行对应 `PluginForHost.waitForNextStartAllowed(DownloadLink, Account)`：
    /// - `start_interval_ms <= 0`：直接写 `lastStartTimestamp=now` 返回。
    /// - 首次（时间戳为 0）：CAS 0→now，不等待，结束时再写 now。
    /// - 已有开始时间：按 `waitMax = (lastStart - now) + ((queuePosition + 1) * wait)` 计算等待，
    ///   每最多 1000ms 唤醒一次并重算；队列位置变化时重算 `waitMax`；
    ///   等待期间向 `downloadLink` 添加 WAIT 进度条目，结束/异常时移除。
    /// - abort：对应上游抛 `PluginException(LinkStatus.ERROR_RETRY)`。
    pub fn wait_for_next_start_allowed<F, G>(
        &self,
        link: &mut DownloadLink,
        start_interval_ms: i64,
        progress: Arc<WaitForNextStartProgress>,
        is_aborting: F,
        now: G,
    ) -> Result<(), PluginException>
    where
        F: Fn() -> bool,
        G: Fn() -> i64,
    {
        let wait = start_interval_ms.max(0);
        if wait == 0 {
            self.last_start_timestamp.store(now(), Ordering::SeqCst);
            return Ok(());
        }
        let link_id = link.get_unique_id().get_id();
        let progress_ref = PluginProgressRef::new(progress.clone());
        let mut result = Ok(());
        {
            let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            let first = self
                .last_start_timestamp
                .compare_exchange(0, now(), Ordering::SeqCst, Ordering::SeqCst)
                .is_ok();
            if !first {
                link.add_plugin_progress(Some(progress_ref.clone()));
                let mut last_queue_position: i64 = -1;
                let mut wait_max: i64 = 0;
                let mut wait_cur: i64 = 0;
                loop {
                    let queue_position = links
                        .iter()
                        .position(|&id| id == link_id)
                        .map(|index| index as i64)
                        .unwrap_or(-1);
                    if queue_position < 0 || is_aborting() {
                        break;
                    }
                    if queue_position != last_queue_position {
                        wait_max = (self.last_start_timestamp.load(Ordering::SeqCst) - now())
                            + ((queue_position + 1) * wait);
                        wait_cur = wait_max;
                        last_queue_position = queue_position;
                    }
                    if wait_cur <= 0 {
                        break;
                    }
                    progress.update_values(wait_cur, wait_max);
                    let w_timeout = 1000.min(wait_cur.max(0));
                    links = self.wait_millis(links, w_timeout);
                    wait_cur -= w_timeout;
                }
                if is_aborting() {
                    result = Err(PluginException::new(link_status::ERROR_RETRY));
                }
            }
            if result.is_ok() {
                self.last_start_timestamp.store(now(), Ordering::SeqCst);
            }
        }
        link.remove_plugin_progress(Some(&progress_ref));
        result
    }

    /// 逐行对应 `PluginForHost.waitForNextConnectionAllowed(DownloadLink)`：
    /// `wait <= 0` 直接写 `lastConnectionTimestamp=now`；否则循环检查
    /// `waitCur = max(0, lastConnection - now + wait)`，abort 返回中断，睡眠后 CAS 更新时间戳。
    pub fn wait_for_next_connection_allowed<F, G>(
        &self,
        timegap_ms: i64,
        is_aborting: F,
        now: G,
    ) -> Result<(), ConnectionWaitError>
    where
        F: Fn() -> bool,
        G: Fn() -> i64,
    {
        let wait = timegap_ms;
        if wait <= 0 {
            self.last_connection_timestamp
                .store(now(), Ordering::SeqCst);
            return Ok(());
        }
        loop {
            let last_connection = self.last_connection_timestamp.load(Ordering::SeqCst);
            let current = now();
            let wait_cur = 0.max(last_connection - current + wait);
            if wait_cur <= 0 {
                self.last_connection_timestamp
                    .store(current, Ordering::SeqCst);
                break;
            }
            if is_aborting() {
                return Err(ConnectionWaitError::Interrupted(
                    "Controller aborted".to_string(),
                ));
            }
            std::thread::sleep(Duration::from_millis(wait_cur as u64));
            if self
                .last_connection_timestamp
                .compare_exchange(last_connection, now(), Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                break;
            }
        }
        Ok(())
    }
}

impl Default for WaitingQueueItem {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn real_now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0)
    }

    #[test]
    fn wait_progress_message_id_icon_and_display_match_anonymous_progress() {
        let progress = WaitForNextStartProgress::new();
        assert_eq!(progress.get_id(), PluginTaskID::Wait);
        assert_eq!(progress.base().get_icon_key().as_deref(), Some("wait"));
        assert!(!progress.is_display_in_progress_column_enabled());
        assert_eq!(progress.get_message(PluginProgressRequestor::Other), None);
        progress.update_values(1500, 5000);
        assert_eq!(progress.get_current(), 1500);
        assert_eq!(progress.get_total(), 5000);
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::Other)
                .as_deref(),
            Some("Wait 1s")
        );
        progress.update_values(65_000, 65_000);
        assert_eq!(
            progress
                .get_message(PluginProgressRequestor::Other)
                .as_deref(),
            Some("Wait 1m:05s")
        );
        progress.update_values(0, 0);
        assert_eq!(progress.get_message(PluginProgressRequestor::Other), None);
    }

    #[test]
    fn waiting_queue_enqueue_remove_index_and_notify() {
        let queue = WaitingQueueItem::with_links(&[10, 20, 30]);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.index_of(10), 0);
        assert_eq!(queue.index_of(30), 2);
        assert_eq!(queue.index_of(40), -1);
        assert!(!queue.enqueue(20));
        assert!(queue.enqueue(40));
        assert_eq!(queue.index_of(40), 3);
        assert!(queue.remove(20));
        assert_eq!(queue.index_of(30), 1);
        assert!(!queue.remove(20));
        queue.notify_all();
        assert!(!queue.is_empty());
    }

    #[test]
    fn start_interval_zero_and_connection_zero_write_timestamps() {
        let queue = WaitingQueueItem::new();
        let mut link = DownloadLink::new("a.bin", "https://example.com/a.bin", "example.com");
        let progress = Arc::new(WaitForNextStartProgress::new());
        let mut now = 1000;
        queue
            .wait_for_next_start_allowed(&mut link, 0, progress.clone(), || false, || now)
            .unwrap();
        assert_eq!(queue.last_start_timestamp(), 1000);
        now = 2000;
        queue
            .wait_for_next_connection_allowed(0, || false, || now)
            .unwrap();
        assert_eq!(queue.last_connection_timestamp(), 2000);
        assert!(link.plugin_progress_entries().is_empty());
    }

    #[test]
    fn start_interval_first_link_skips_wait_and_second_link_waits_by_queue_position() {
        let mut first = DownloadLink::new("a.bin", "https://example.com/a.bin", "example.com");
        let mut second = DownloadLink::new("b.bin", "https://example.com/b.bin", "example.com");
        let queue = WaitingQueueItem::with_links(&[
            first.get_unique_id().get_id(),
            second.get_unique_id().get_id(),
        ]);
        let progress = Arc::new(WaitForNextStartProgress::new());
        queue
            .wait_for_next_start_allowed(&mut first, 100, progress.clone(), || false, real_now)
            .unwrap();
        let started = queue.last_start_timestamp();
        assert!(started > 0);
        // 第二项等待 (pos+1)*interval，受 lastStart - now 影响；此处保证至少等约 100ms。
        let begin = real_now();
        queue
            .wait_for_next_start_allowed(&mut second, 100, progress.clone(), || false, real_now)
            .unwrap();
        let elapsed = real_now() - begin;
        assert!(elapsed >= 80, "expected wait ~100ms, got {elapsed}ms");
        assert!(queue.last_start_timestamp() >= started);
        assert!(second.plugin_progress_entries().is_empty());
    }

    #[test]
    fn start_interval_abort_returns_error_retry_and_removes_progress() {
        let mut first = DownloadLink::new("a.bin", "https://example.com/a.bin", "example.com");
        let mut second = DownloadLink::new("b.bin", "https://example.com/b.bin", "example.com");
        let queue = WaitingQueueItem::with_links(&[
            first.get_unique_id().get_id(),
            second.get_unique_id().get_id(),
        ]);
        let progress = Arc::new(WaitForNextStartProgress::new());
        queue
            .wait_for_next_start_allowed(&mut first, 500, progress.clone(), || false, real_now)
            .unwrap();
        let aborted = Arc::new(AtomicBool::new(true));
        let abort_flag = aborted.clone();
        let err = queue
            .wait_for_next_start_allowed(
                &mut second,
                500,
                progress.clone(),
                move || abort_flag.load(Ordering::SeqCst),
                real_now,
            )
            .unwrap_err();
        assert!(err.link_status.has_status(link_status::ERROR_RETRY));
        assert!(second.plugin_progress_entries().is_empty());
    }

    #[test]
    fn connection_interval_waits_then_abort_returns_interrupted() {
        let queue = WaitingQueueItem::new();
        queue.set_last_connection_timestamp(real_now());
        let aborted = Arc::new(AtomicBool::new(true));
        let abort_flag = aborted.clone();
        let err = queue
            .wait_for_next_connection_allowed(
                500,
                move || abort_flag.load(Ordering::SeqCst),
                real_now,
            )
            .unwrap_err();
        assert_eq!(
            err,
            ConnectionWaitError::Interrupted("Controller aborted".to_string())
        );
        let before = real_now();
        queue.set_last_connection_timestamp(before - 100);
        queue
            .wait_for_next_connection_allowed(30, || false, real_now)
            .unwrap();
        assert!(queue.last_connection_timestamp() >= before);
    }
}
