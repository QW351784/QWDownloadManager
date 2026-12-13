//! 上游 `utils/speedlimiter/SpeedLimiter.kt` 与 `OkioCustomizedThrottler.kt`
//! 的逐行移植：按字节/秒分配读取额度，多个下载器共享同一限速器时按组限速。
//!
//! Okio 用 `System.nanoTime` 与 `Condition` 等待；Rust 这里用
//! `Instant` 的相对纳秒和 `Condvar::wait_timeout`，分配公式保持一致。

use std::io::{self, Read};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::connection::SpeedLimiter;

/// 上游默认 `waitByteCount = 8 * 1024`。
const WAIT_BYTE_COUNT: i64 = 8 * 1024;
/// 上游默认 `maxByteCount = 256 * 1024`。
const MAX_BYTE_COUNT: i64 = 256 * 1024;
const NANOS_PER_SECOND: i128 = 1_000_000_000;

#[derive(Debug)]
struct ThrottleState {
    bytes_per_second: i64,
    wait_byte_count: i64,
    max_byte_count: i64,
    allocated_until_nanos: i64,
}

#[derive(Debug)]
struct LimiterCore {
    start: Instant,
    state: Mutex<ThrottleState>,
    changed: Condvar,
}

/// 上游 `SpeedLimiter`：克隆后共享同一个节流器。
#[derive(Clone, Debug)]
pub struct AbSpeedLimiter {
    core: Arc<LimiterCore>,
}

impl AbSpeedLimiter {
    /// `bytesPerSecond = 0` 表示不限速。
    pub fn new(bytes_per_second: i64) -> Self {
        Self {
            core: Arc::new(LimiterCore {
                start: Instant::now(),
                state: Mutex::new(ThrottleState {
                    bytes_per_second: bytes_per_second.max(0),
                    wait_byte_count: WAIT_BYTE_COUNT,
                    max_byte_count: MAX_BYTE_COUNT,
                    allocated_until_nanos: 0,
                }),
                changed: Condvar::new(),
            }),
        }
    }

    pub fn bytes_per_second_value(&self) -> i64 {
        self.lock().bytes_per_second
    }

    /// 上游 `bytesPerSecond(bytesPerSecond, changeImmediately = true)`：
    /// 修改速率时把 `allocatedUntil` 归零，避免旧速率下预分配的额度继续生效。
    pub fn bytes_per_second(&self, bytes_per_second: i64) {
        assert!(bytes_per_second >= 0);
        let now = self.now_nanos();
        let mut state = self.lock();
        state.allocated_until_nanos = now;
        state.bytes_per_second = bytes_per_second;
        self.core.changed.notify_all();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ThrottleState> {
        self.core
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn now_nanos(&self) -> i64 {
        self.core.start.elapsed().as_nanos().min(i64::MAX as u128) as i64
    }

    /// 上游 `take(byteCount)`：返回本次允许读取的字节数，额度不足时阻塞等待。
    pub fn take(&self, byte_count: i64) -> i64 {
        assert!(byte_count > 0);
        let mut state = self.lock();
        loop {
            let now = self.now_nanos();
            let result = byte_count_or_wait_nanos(&mut state, now, byte_count);
            if result >= 0 {
                return result;
            }
            let wait = Duration::from_nanos((-result) as u64);
            let (next, _) = self
                .core
                .changed
                .wait_timeout(state, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
    }
}

impl SpeedLimiter for AbSpeedLimiter {
    fn wrap(&self, source: Box<dyn Read + Send>) -> Box<dyn Read + Send> {
        Box::new(ThrottledReader {
            inner: source,
            limiter: self.clone(),
        })
    }
}

struct ThrottledReader {
    inner: Box<dyn Read + Send>,
    limiter: AbSpeedLimiter,
}

impl Read for ThrottledReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let allowed = self.limiter.take(buf.len() as i64) as usize;
        let limit = allowed.min(buf.len());
        self.inner.read(&mut buf[..limit])
    }
}

/// 上游 `byteCountOrWaitNanos`：正数是可立即读取的字节数，负数是要等待的纳秒数。
fn byte_count_or_wait_nanos(state: &mut ThrottleState, now: i64, byte_count: i64) -> i64 {
    if state.bytes_per_second == 0 {
        return byte_count;
    }
    let idle_in_nanos = state.allocated_until_nanos.saturating_sub(now).max(0);
    let immediate_bytes =
        state.max_byte_count - nanos_to_bytes(idle_in_nanos, state.bytes_per_second);

    if immediate_bytes >= byte_count {
        state.allocated_until_nanos = now
            .saturating_add(idle_in_nanos)
            .saturating_add(bytes_to_nanos(byte_count, state.bytes_per_second));
        return byte_count;
    }

    if immediate_bytes >= state.wait_byte_count {
        state.allocated_until_nanos =
            now.saturating_add(bytes_to_nanos(state.max_byte_count, state.bytes_per_second));
        return immediate_bytes;
    }

    let min_byte_count = state.wait_byte_count.min(byte_count);
    let min_wait_nanos = idle_in_nanos.saturating_add(bytes_to_nanos(
        min_byte_count - state.max_byte_count,
        state.bytes_per_second,
    ));

    if min_wait_nanos == 0 {
        state.allocated_until_nanos =
            now.saturating_add(bytes_to_nanos(state.max_byte_count, state.bytes_per_second));
        return min_byte_count;
    }

    -min_wait_nanos
}

fn nanos_to_bytes(nanos: i64, bytes_per_second: i64) -> i64 {
    let value = nanos as i128 * bytes_per_second as i128 / NANOS_PER_SECOND;
    value.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

fn bytes_to_nanos(bytes: i64, bytes_per_second: i64) -> i64 {
    let value = bytes as i128 * NANOS_PER_SECOND / bytes_per_second as i128;
    value.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_means_unlimited() {
        let limiter = AbSpeedLimiter::new(0);
        assert_eq!(limiter.take(300 * 1024), 300 * 1024);
    }

    #[test]
    fn first_take_uses_burst_capacity() {
        // 默认 maxByteCount=256 KiB：在额度未耗尽前请求可立即满足。
        let limiter = AbSpeedLimiter::new(1024);
        assert_eq!(limiter.take(64 * 1024), 64 * 1024);
        assert_eq!(limiter.take(64 * 1024), 64 * 1024);
    }

    #[test]
    fn oversized_take_returns_burst_block() {
        let limiter = AbSpeedLimiter::new(1024);
        assert_eq!(limiter.take(300 * 1024), 256 * 1024);
    }

    #[test]
    fn changing_speed_resets_allocated_budget() {
        let limiter = AbSpeedLimiter::new(1024);
        assert_eq!(limiter.take(300 * 1024), 256 * 1024);
        limiter.bytes_per_second(0);
        assert_eq!(limiter.take(300 * 1024), 300 * 1024);
        assert_eq!(limiter.bytes_per_second_value(), 0);
    }

    #[test]
    fn wrapped_reader_never_reads_more_than_allowed_and_passes_data() {
        let source = Box::new(io::Cursor::new(vec![7u8; 8192]));
        let limiter = AbSpeedLimiter::new(0);
        let mut reader = limiter.wrap(source);
        let mut buffer = [0u8; 8192];
        let read = reader.read(&mut buffer).unwrap();
        assert!(read > 0);
        assert!(buffer[..read].iter().all(|byte| *byte == 7));
    }
}
