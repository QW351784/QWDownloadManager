//! 上游 `downloaders/web/SpeedLimiter.kt` 的逐行移植。
//!
//! Kotlin 的 `CountDownLatch.await(timeout)` 起“可被 `disable()` 打断的睡眠”作用，
//! Rust 这里用 `Mutex + Condvar` 的限时等待实现同一语义。

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// 上游 `CoreConfig` 中限速器关心的两项。
#[derive(Clone, Copy, Debug, Default)]
pub struct CoreConfig {
    pub speed_limiter_enabled: bool,
    /// 单位 KiB/s，与上游一致。
    pub speed_limit: i64,
    pub max_segments: i32,
    /// 完成时把服务器 `Last-Modified` 设到成品文件（上游 `getServerTime`，默认关）。
    pub get_server_time: bool,
}

impl CoreConfig {
    /// 上游默认：分段数 8、限速关闭。
    pub fn with_max_segments(max_segments: i32) -> Self {
        Self {
            speed_limiter_enabled: false,
            speed_limit: 0,
            max_segments,
            get_server_time: false,
        }
    }
}

#[derive(Default)]
struct LimiterState {
    last_tick: i64,
    last_bytes: i64,
    disabled: bool,
}

/// 上游 `SpeedLimiter`：按已下载字节数计算应睡多久，超出限速就等待。
pub struct SpeedLimiter {
    config: CoreConfig,
    state: Mutex<LimiterState>,
    wake: Condvar,
}

fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl SpeedLimiter {
    pub fn new(config: CoreConfig) -> Self {
        Self {
            config,
            state: Mutex::new(LimiterState::default()),
            wake: Condvar::new(),
        }
    }

    /// 上游 `throttleIfNeeded(downloaded)`。
    pub fn throttle_if_needed(&self, downloaded: i64) {
        let speed_limit = self.speed_limit();
        if speed_limit < 1 {
            // 关闭时忘掉基线：重新打开后从当时算起，而不是把中间的下载量都补睡。
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.last_bytes = 0;
            state.last_tick = 0;
            return;
        }
        let (actual_spent, diff) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.last_bytes == 0 || state.last_tick == 0 {
                state.last_bytes = downloaded;
                state.last_tick = now_millis();
                return;
            }
            let max_bytes_per_ms = speed_limit as f64 * 1024.0 / 1000.0;
            let now = now_millis();
            let actual_spent = now - state.last_tick;
            if actual_spent < 1 {
                return;
            }
            let diff = downloaded - state.last_bytes;
            state.last_bytes = downloaded;
            state.last_tick = now;
            let expected_spent = diff as f64 / max_bytes_per_ms;
            (actual_spent, expected_spent)
        };
        if (actual_spent as f64) < diff {
            let sleep_ms = (diff - actual_spent as f64).ceil() as u64;
            self.sleep(sleep_ms);
        }
    }

    /// 上游 `disable()`：唤醒等待并永久关闭。
    pub fn disable(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.disabled = true;
        self.wake.notify_all();
    }

    fn sleep(&self, interval_ms: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.disabled {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(interval_ms);
        loop {
            if state.disabled {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            let (guard, result) = self
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if result.timed_out() {
                return;
            }
        }
    }

    /// 上游 `getSpeedLimit()`。
    fn speed_limit(&self) -> i64 {
        if self.config.speed_limiter_enabled && self.config.speed_limit > 0 {
            self.config.speed_limit
        } else {
            0
        }
    }
}

/// 供测试测量睡眠时长。
pub fn elapsed_ms(start: Instant) -> i64 {
    start.elapsed().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_limit_does_not_sleep() {
        let limiter = SpeedLimiter::new(CoreConfig::default());
        let start = Instant::now();
        limiter.throttle_if_needed(1024);
        limiter.throttle_if_needed(2048);
        assert!(elapsed_ms(start) < 50);
    }

    #[test]
    fn over_limit_sleeps_roughly_the_difference() {
        let limiter = SpeedLimiter::new(CoreConfig {
            speed_limiter_enabled: true,
            // 2048 KiB/s => 约 2 MiB/s；一次 1 MiB 应耗时约 500 ms。
            speed_limit: 2048,
            max_segments: 8,
            get_server_time: false,
        });
        // 上游要两次非零采样才建立基线，第二次到第三次之间要有真实时间差。
        limiter.throttle_if_needed(1);
        std::thread::sleep(Duration::from_millis(10));
        let start = Instant::now();
        limiter.throttle_if_needed(1 + 1024 * 1024);
        let slept = elapsed_ms(start);
        assert!(slept >= 400, "slept {slept} ms");
    }

    #[test]
    fn disable_wakes_the_sleeper() {
        let limiter = SpeedLimiter::new(CoreConfig {
            speed_limiter_enabled: true,
            speed_limit: 100,
            max_segments: 8,
            get_server_time: false,
        });
        limiter.throttle_if_needed(1);
        limiter.throttle_if_needed(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                limiter.disable();
            });
            let start = Instant::now();
            limiter.throttle_if_needed(2 + 512 * 1024);
            assert!(elapsed_ms(start) < 400);
        });
    }
}
