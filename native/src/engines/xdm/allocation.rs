//! 上游 `PartAllocation.kt`：在不能打洞的文件系统（FAT32/exFAT）上按
//! 512 KiB 步长从前往后填充分片文件，让进度可见、暂停可打断。
//!
//! Kotlin 的 `synchronized + wait` 在这里落成 `Mutex + Condvar`；
//! `Guarded` 写入包装由执行层在每次 `write` 前调用 `wait_writes_allowed` 实现。

use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// 每步增长的文件长度。
pub const STEP: i64 = 512 * 1024;
/// 每写这么多强制刷盘。
pub const FLUSH_EVERY: i64 = 8 * 1024 * 1024;
/// 小于这个长度直接一次性分配。
pub const MIN_BYTES: i64 = 8 * 1024 * 1024;
const WAIT_MS: u64 = 250;

#[derive(Debug, Default)]
struct AllocState {
    active: bool,
    failure: Option<String>,
}

#[derive(Debug)]
struct Inner {
    state: Mutex<AllocState>,
    changed: Condvar,
}

#[derive(Clone, Debug)]
pub struct PartAllocation {
    inner: Arc<Inner>,
}

impl Default for PartAllocation {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(AllocState::default()),
                changed: Condvar::new(),
            }),
        }
    }
}

impl PartAllocation {
    pub fn new() -> Self {
        Self::default()
    }

    /// 开始阻塞所有数据写入，直到 `finish` 或 `fail`。
    pub fn begin(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.failure = None;
        state.active = true;
    }

    /// 文件已填满，后续写入直接放行。
    pub fn finish(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active = false;
        self.inner.changed.notify_all();
    }

    /// 填充失败：等待中的写入和之后的写入都返回错误。
    pub fn fail(&self, error: impl Into<String>) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.failure = Some(error.into());
        state.active = false;
        self.inner.changed.notify_all();
    }

    pub fn is_active(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
    }

    pub fn failure(&self) -> Option<String> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failure
            .clone()
    }

    /// 上游 `Guarded.write` 的等待部分：文件未填满时等待；填充失败或
    /// `closed()` 为真时立即返回错误。
    pub fn wait_writes_allowed(&self, closed: impl Fn() -> bool) -> io::Result<()> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if closed() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "output closed while allocating part file",
                ));
            }
            if let Some(failure) = &state.failure {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("Could not allocate the part file: {failure}"),
                ));
            }
            if !state.active {
                return Ok(());
            }
            let (next, _) = self
                .inner
                .changed
                .wait_timeout(state, Duration::from_millis(WAIT_MS))
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn begin_blocks_until_finish() {
        let allocation = PartAllocation::new();
        allocation.begin();
        assert!(allocation.is_active());
        let wait = allocation.clone();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = wait.wait_writes_allowed(|| false);
            tx.send(result.is_ok()).unwrap();
        });
        thread::sleep(Duration::from_millis(20));
        assert!(rx.try_recv().is_err(), "写入不应提前放行");
        allocation.finish();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), true);
        handle.join().unwrap();
        assert!(!allocation.is_active());
        assert!(allocation.wait_writes_allowed(|| false).is_ok());
    }

    #[test]
    fn failure_reaches_waiting_writer() {
        let allocation = PartAllocation::new();
        allocation.begin();
        allocation.fail("disk full");
        let error = allocation.wait_writes_allowed(|| false).unwrap_err();
        assert!(error.to_string().contains("disk full"));
        assert_eq!(allocation.failure().as_deref(), Some("disk full"));
    }

    #[test]
    fn closed_writer_is_interrupted() {
        let allocation = PartAllocation::new();
        allocation.begin();
        let error = allocation.wait_writes_allowed(|| true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }
}
