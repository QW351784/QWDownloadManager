//! Gopeed HTTP Fetcher 的基础状态机。
//!
//! 对应上游 `internal/protocol/http/fetcher.go` 顶部：常量、错误语义、
//! Fetcher/Connection 状态、Chunk 区间，以及慢启动控制器。真正发请求的
//! 连接循环随后接上，这里先把状态与边界条件固定下来。

use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 等待响应头的上限；响应体由读超时单独保护。
pub const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
pub const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// 快速失败重试的最小连接超时。
pub const MIN_FAST_FAIL_TIMEOUT: Duration = Duration::from_secs(3);

/// 工作窃取：只有受害连接剩余工作量超过 3 秒才偷。
pub const STEAL_THRESHOLD_SECONDS: u64 = 3;
/// 工作窃取的最小块，避免把区间切得过碎。
pub const STEAL_MIN_CHUNK_SIZE: i64 = 512 * 1024;
/// 每个连接复用一次的读缓冲；256 连接时每任务 16 MiB。
pub const CONN_READ_BUFFER_SIZE: usize = 64 * 1024;

pub const ERR_RESPONSE_HEADER_TIMEOUT: &str = "timed out waiting for response headers";
pub const ERR_RANGE_REQUEST_IGNORED: &str = "server ignored HTTP range request";
pub const ERR_INVALID_RANGE_RESPONSE: &str = "invalid HTTP range response";
pub const ERR_INCOMPLETE_RESPONSE: &str = "incomplete HTTP response";

/// 与上游 `fetcherState` 一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetcherState {
    Idle,
    Resolving,
    Resolved,
    SlowStart,
    Steady,
    Paused,
    Done,
    Error,
}

/// 与上游 `connectionState` 一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    NotStarted,
    Connecting,
    Downloading,
    Completed,
    Failed,
}

/// 与上游 `connectionRole` 一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionRole {
    /// 初始探测 + 临时下载。
    Resolve,
    /// 从 Resolve 接管后的第一条主连接。
    Primary,
    /// 后续工作连接。
    Worker,
}

/// 上游 `chunk`：闭区间，`end` 在开放式 Range 响应揭示总长度前为 `None`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub begin: i64,
    pub end: Option<i64>,
    pub downloaded: i64,
}

impl Chunk {
    pub fn new(begin: i64, end: i64) -> Self {
        Self {
            begin,
            end: Some(end),
            downloaded: 0,
        }
    }

    pub fn new_open_ended(begin: i64) -> Self {
        Self {
            begin,
            end: None,
            downloaded: 0,
        }
    }

    /// 剩余字节数；开放式区间在确定 `end` 前调用属于上游同样的编程错误。
    pub fn remain(&self) -> i64 {
        let end = self.end.expect("open-ended chunk has no end yet");
        end - self.begin + 1 - self.downloaded
    }

    pub fn open_ended(&self) -> bool {
        self.end.is_none()
    }

    pub fn set_end(&mut self, end: i64) {
        self.end = Some(end);
    }
}

/// 上游 `connection` 的 Rust 版；连接身份用 `id` 表示，供重试策略索引。
#[derive(Clone, Debug)]
pub struct Connection {
    pub id: u64,
    pub role: ConnectionRole,
    pub state: ConnectionState,
    pub chunk: Chunk,
    pub downloaded: i64,
    pub completed: bool,

    /// 已放弃：本次尝试的失败是最终结果。
    pub failed: bool,
    pub exited: bool,
    /// 自上次有效响应以来失败的请求数。
    pub retry_times: i32,
    pub last_error: Option<String>,

    /// 工作窃取用的瞬时速度。
    pub speed: i64,
    pub last_speed_check_ns: i64,
    pub last_speed_download: i64,
    pub cancelled: bool,
}

impl Connection {
    pub fn new(id: u64, role: ConnectionRole, chunk: Chunk) -> Self {
        Self {
            id,
            role,
            state: ConnectionState::NotStarted,
            chunk,
            downloaded: 0,
            completed: false,
            failed: false,
            exited: false,
            retry_times: 0,
            last_error: None,
            speed: 0,
            last_speed_check_ns: 0,
            last_speed_download: 0,
            cancelled: false,
        }
    }
}

#[derive(Default)]
struct SlowStartInner {
    max_connections: usize,
    total_launched: usize,
    batch_pending: usize,
    batch_ready: usize,
    next_batch_size: usize,
    paused: bool,
    signal: bool,
}

/// 上游 `slowStartController`：连接数按 1 → 2 → 4 → 8 … 扩张，封顶到上限。
pub struct SlowStartController {
    inner: Mutex<SlowStartInner>,
    expansion: Condvar,
}

impl SlowStartController {
    pub fn new(max_connections: usize) -> Self {
        Self {
            inner: Mutex::new(SlowStartInner {
                max_connections,
                next_batch_size: 1,
                ..SlowStartInner::default()
            }),
            expansion: Condvar::new(),
        }
    }

    /// 本批全部拿到响应时返回 true。
    pub fn on_connect_success(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner.batch_ready += 1;
        if inner.batch_ready >= inner.batch_pending {
            inner.signal = true;
            self.expansion.notify_all();
            return true;
        }
        false
    }

    /// 一个连接失败：减少待定数；整批归零也触发扩张。
    pub fn on_connect_failed(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.batch_pending > 0 {
            inner.batch_pending -= 1;
        }
        if inner.batch_pending == 0 {
            inner.signal = true;
            self.expansion.notify_all();
        }
    }

    /// 下一批应启动多少连接；到达上限或暂停时返回 0。
    pub fn get_next_batch_size(&self) -> usize {
        let inner = self.inner.lock().unwrap();
        if inner.paused {
            return 0;
        }
        let remaining = inner.max_connections.saturating_sub(inner.total_launched);
        if remaining == 0 {
            return 0;
        }
        inner.next_batch_size.min(remaining)
    }

    /// 确认一批连接正在启动，并推进下一批大小。
    pub fn commit_batch(&self, count: usize) {
        let mut inner = self.inner.lock().unwrap();
        inner.total_launched += count;
        if inner.next_batch_size == 1 {
            // 从 1 开始平方永远不会增长，先跳到 2。
            inner.next_batch_size = 2.min(inner.max_connections);
        } else if inner.next_batch_size > inner.max_connections / inner.next_batch_size {
            // 先判断再乘，避免整数溢出。
            inner.next_batch_size = inner.max_connections;
        } else {
            inner.next_batch_size *= inner.next_batch_size;
        }
        inner.batch_pending = count;
        inner.batch_ready = 0;
    }

    pub fn signal_expansion(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.signal = true;
        self.expansion.notify_all();
    }

    /// 等待一次扩张信号；返回 false 表示超时。
    pub fn wait_expansion(&self, timeout: Duration) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.signal {
            inner.signal = false;
            return true;
        }
        let (guard, result) = self
            .expansion
            .wait_timeout(inner, timeout)
            .expect("slow start mutex poisoned");
        inner = guard;
        if inner.signal {
            inner.signal = false;
            return true;
        }
        let _ = result;
        false
    }

    pub fn pause(&self) {
        self.inner.lock().unwrap().paused = true;
    }

    pub fn resume(&self) {
        self.inner.lock().unwrap().paused = false;
    }

    pub fn total_launched(&self) -> usize {
        self.inner.lock().unwrap().total_launched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch_sequence(max: usize) -> Vec<usize> {
        let controller = SlowStartController::new(max);
        let mut launched = 0;
        let mut sequence = Vec::new();
        while launched < max {
            let next = controller.get_next_batch_size();
            assert!(next > 0, "未到上限时必须还能启动连接");
            sequence.push(next);
            controller.commit_batch(next);
            launched += next;
        }
        assert_eq!(launched, max, "必须恰好达到连接上限");
        sequence
    }

    #[test]
    fn slow_start_reaches_exact_connection_cap() {
        assert_eq!(batch_sequence(5), vec![1, 2, 2]);
        assert_eq!(batch_sequence(8), vec![1, 2, 4, 1]);
        assert_eq!(batch_sequence(9), vec![1, 2, 4, 2]);
        assert_eq!(batch_sequence(16), vec![1, 2, 4, 9]);
    }

    #[test]
    fn paused_controller_starts_nothing() {
        let controller = SlowStartController::new(4);
        controller.pause();
        assert_eq!(controller.get_next_batch_size(), 0);
        controller.resume();
        assert_eq!(controller.get_next_batch_size(), 1);
    }

    #[test]
    fn chunk_remain_and_open_end_match_upstream() {
        let mut chunk = Chunk::new(100, 199);
        assert_eq!(chunk.remain(), 100);
        chunk.downloaded = 40;
        assert_eq!(chunk.remain(), 60);

        let mut open = Chunk::new_open_ended(100);
        assert!(open.open_ended());
        open.set_end(299);
        assert_eq!(open.remain(), 200);
    }

    #[test]
    fn success_and_failure_complete_a_batch() {
        let controller = SlowStartController::new(4);
        controller.commit_batch(2);
        assert!(!controller.on_connect_success());
        assert!(controller.on_connect_success());

        controller.commit_batch(2);
        controller.on_connect_failed();
        controller.on_connect_failed();
        assert!(controller.wait_expansion(Duration::from_millis(1)));
    }
}
