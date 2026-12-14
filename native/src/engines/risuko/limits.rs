//! 逐行移植自 Risuko `crates/risuko-util/src/limiter.rs` 与
//! `crates/risuko-engine/src/engine/speed_limiter.rs`（v1.6，commit 5e2c66c）。
//!
//! 保留上游全部限速语义：2 秒突发窗口、微秒级时间槽、epoch 重调即失效、
//! 全局+任务两级 `Throttle`、EMA 采样与 `parse_speed_limit` 单位解析。
//!
//! 差异仅在并发原语：上游 `tokio::sync::Notify` + `tokio::time::Instant` 换成
//! 本项目同步栈的 `Condvar` + `std::time::Instant`，`async acquire` 改为阻塞
//! `acquire`，其余算法逐行一致。

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const BURST_WINDOW_US: u64 = 2_000_000;
const EPOCH_SHIFT: u32 = 48;
const TIME_MASK: u64 = (1 << EPOCH_SHIFT) - 1;

/// 上游最小 EMA 采样间隔（秒）。
pub const MIN_EMA_SAMPLE_SECS: f64 = 0.1;

pub struct RateLimiter {
    limit_bps: AtomicU64,
    state: AtomicU64,
    retuned: Mutex<u64>,
    signal: Condvar,
    start: Instant,
}

struct Charge {
    epoch: u64,
    deadline: Option<Instant>,
}

impl fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimiter")
            .field("limit_bps", &self.limit_bps())
            .finish()
    }
}

impl RateLimiter {
    pub fn new(limit_bps: u64) -> Self {
        let now = Instant::now();
        let start = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        Self {
            limit_bps: AtomicU64::new(limit_bps),
            state: AtomicU64::new(0),
            retuned: Mutex::new(0),
            signal: Condvar::new(),
            start,
        }
    }

    pub fn unlimited() -> Self {
        Self::new(0)
    }

    pub fn set_limit(&self, bps: u64) {
        if self.limit_bps.swap(bps, Ordering::AcqRel) != bps {
            let _ = self
                .state
                .try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
                    Some(((s >> EPOCH_SHIFT) + 1) << EPOCH_SHIFT)
                });
            if let Ok(mut epoch) = self.retuned.lock() {
                *epoch = epoch.wrapping_add(1);
            }
            self.signal.notify_all();
        }
    }

    fn epoch(&self) -> u64 {
        self.state.load(Ordering::Acquire) >> EPOCH_SHIFT
    }

    pub fn limit_bps(&self) -> u64 {
        self.limit_bps.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn is_unlimited(&self) -> bool {
        self.limit_bps() == 0
    }

    fn now_us(&self) -> u64 {
        Instant::now()
            .saturating_duration_since(self.start)
            .as_micros() as u64
    }

    fn reserve(&self, bytes: u64, limit: u64, epoch: u64) -> Option<u64> {
        let cost_us = (bytes as u128 * 1_000_000).div_ceil(limit as u128) as u64;
        loop {
            let now_us = self.now_us();
            let cur = self.state.load(Ordering::Acquire);
            if cur >> EPOCH_SHIFT != epoch {
                return None;
            }
            let base = (cur & TIME_MASK).max(now_us.saturating_sub(BURST_WINDOW_US));
            let new_va = base.saturating_add(cost_us).min(TIME_MASK);
            if self
                .state
                .compare_exchange_weak(
                    cur,
                    (epoch << EPOCH_SHIFT) | new_va,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Some(new_va.saturating_sub(now_us));
            }
        }
    }

    fn charge(&self, bytes: u64) -> Charge {
        loop {
            let epoch = self.epoch();
            let limit = self.limit_bps.load(Ordering::Acquire);
            if limit == 0 {
                return Charge {
                    epoch,
                    deadline: None,
                };
            }
            if let Some(wait_us) = self.reserve(bytes, limit, epoch) {
                return Charge {
                    epoch,
                    deadline: (wait_us > 0)
                        .then(|| Instant::now() + Duration::from_micros(wait_us)),
                };
            }
        }
    }

    /// 申请 `bytes` 字节配额，必要时阻塞到窗口允许为止。
    pub fn acquire(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        'reserve: loop {
            let epoch = self.epoch();
            let limit = self.limit_bps.load(Ordering::Acquire);
            if limit == 0 {
                return;
            }
            let Some(wait_us) = self.reserve(bytes as u64, limit, epoch) else {
                continue 'reserve;
            };
            if wait_us == 0 {
                return;
            }
            let deadline = Instant::now() + Duration::from_micros(wait_us);
            let mut seen = match self.retuned.lock() {
                Ok(guard) => *guard,
                Err(poisoned) => *poisoned.into_inner(),
            };
            loop {
                if self.epoch() != epoch {
                    continue 'reserve;
                }
                let now = Instant::now();
                if now >= deadline {
                    return;
                }
                let wait = deadline.saturating_duration_since(now);
                match self.retuned.lock() {
                    Ok(guard) => {
                        if *guard != seen {
                            seen = *guard;
                            continue 'reserve;
                        }
                        let (guard, _) = match self.signal.wait_timeout(guard, wait) {
                            Ok(pair) => pair,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        if *guard != seen {
                            seen = *guard;
                            continue 'reserve;
                        }
                    }
                    Err(poisoned) => {
                        drop(poisoned.into_inner());
                        std::thread::sleep(wait);
                    }
                }
            }
        }
    }
}

/// 全局 + 任务两级限速，等价上游 `risuko_bt::limiter::Throttle`。
#[derive(Clone, Debug)]
pub struct Throttle {
    global: Arc<RateLimiter>,
    task: Arc<RateLimiter>,
}

impl Throttle {
    pub fn new(global: Arc<RateLimiter>, task: Arc<RateLimiter>) -> Self {
        Self { global, task }
    }

    pub fn unlimited() -> Self {
        Self::new(
            Arc::new(RateLimiter::unlimited()),
            Arc::new(RateLimiter::unlimited()),
        )
    }

    pub fn global(&self) -> &Arc<RateLimiter> {
        &self.global
    }

    pub fn task(&self) -> &Arc<RateLimiter> {
        &self.task
    }

    pub fn acquire(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        loop {
            let g = self.global.charge(bytes as u64);
            let t = self.task.charge(bytes as u64);
            let Some(deadline) = g.deadline.max(t.deadline) else {
                return;
            };
            if self.global.epoch() != g.epoch || self.task.epoch() != t.epoch {
                continue;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            std::thread::sleep(deadline.saturating_duration_since(now));
            if self.global.epoch() == g.epoch && self.task.epoch() == t.epoch {
                return;
            }
        }
    }
}

/// 两级限速里更严的那个；0 表示不限。
pub fn tightest(a: u64, b: u64) -> u64 {
    match (a, b) {
        (0, x) | (x, 0) => x,
        (a, b) => a.min(b),
    }
}

pub fn parse_speed_limit(value: &serde_json::Value) -> u64 {
    match value {
        serde_json::Value::Number(n) => n.as_u64().unwrap_or(0),
        serde_json::Value::String(s) => parse_speed_limit_str(s),
        _ => 0,
    }
}

fn parse_speed_limit_str(s: &str) -> u64 {
    let s = s.trim();
    let (num_part, multiplier) = match s.as_bytes().last() {
        Some(b'G' | b'g') => (&s[..s.len() - 1], 1024.0 * 1024.0 * 1024.0),
        Some(b'M' | b'm') => (&s[..s.len() - 1], 1024.0 * 1024.0),
        Some(b'K' | b'k') => (&s[..s.len() - 1], 1024.0),
        _ => (s, 1.0),
    };
    let n = num_part.trim();
    if let Ok(int) = n.parse::<u64>() {
        return int.saturating_mul(multiplier as u64);
    }
    match n.parse::<f64>() {
        Ok(f) if f.is_finite() && f > 0.0 => (f * multiplier) as u64,
        _ => {
            tracing_warn(s);
            0
        }
    }
}

fn tracing_warn(s: &str) {
    eprintln!("invalid speed limit {s:?}, treating as unlimited");
}

#[derive(Default)]
pub struct SpeedEma {
    ema: f64,
    initialized: bool,
}

impl SpeedEma {
    const ALPHA: f64 = 0.3;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, bytes: u64, elapsed_secs: f64) -> u64 {
        let instant = bytes as f64 / elapsed_secs;
        self.ema = if self.initialized {
            Self::ALPHA * instant + (1.0 - Self::ALPHA) * self.ema
        } else {
            self.initialized = true;
            instant
        };
        self.ema as u64
    }

    pub fn get(&self) -> u64 {
        self.ema as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tightest_prefers_the_stricter_side() {
        assert_eq!(tightest(0, 1024), 1024);
        assert_eq!(tightest(1024, 0), 1024);
        assert_eq!(tightest(0, 0), 0);
        assert_eq!(tightest(4096, 1024), 1024);
    }

    #[test]
    fn speed_ema_seeds_on_first_sample() {
        let mut ema = SpeedEma::new();
        assert_eq!(ema.update(1000, 1.0), 1000);
        let next = ema.update(2000, 1.0);
        assert!((1000..2000).contains(&next), "got {next}");
    }

    #[test]
    fn speed_ema_does_not_reseed_after_decay_below_one() {
        let mut ema = SpeedEma::new();
        assert_eq!(ema.update(1, 10.0), 0);
        assert_eq!(ema.get(), 0);
        let next = ema.update(1000, 1.0);
        assert!(next > 0 && next < 1000, "expected EMA blend, got {next}");
    }

    #[test]
    fn parse_limits() {
        assert_eq!(parse_speed_limit(&json!(0)), 0);
        assert_eq!(parse_speed_limit(&json!("0")), 0);
        assert_eq!(parse_speed_limit(&json!("10K")), 10 * 1024);
        assert_eq!(parse_speed_limit(&json!("10k")), 10 * 1024);
        assert_eq!(parse_speed_limit(&json!("5M")), 5 * 1024 * 1024);
        assert_eq!(parse_speed_limit(&json!("5m")), 5 * 1024 * 1024);
        assert_eq!(parse_speed_limit(&json!("1024")), 1024);
        assert_eq!(parse_speed_limit(&json!("1G")), 1024 * 1024 * 1024);
        assert_eq!(parse_speed_limit(&json!("1.5M")), 1536 * 1024);
        assert_eq!(parse_speed_limit(&json!(" 10 M")), 10 * 1024 * 1024);
        assert_eq!(parse_speed_limit(&json!("abc")), 0);
        assert_eq!(parse_speed_limit(&json!("")), 0);
        assert_eq!(parse_speed_limit(&json!(null)), 0);
    }

    #[test]
    fn unlimited_returns_immediately() {
        let lim = RateLimiter::new(0);
        let start = Instant::now();
        lim.acquire(10 * 1024 * 1024);
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn oversized_acquire_eventually_completes() {
        let lim = RateLimiter::new(1024);
        let start = Instant::now();
        lim.acquire(8 * 1024);
        assert!(start.elapsed() < Duration::from_secs(60));
    }

    #[test]
    fn limited_throttles_then_refills() {
        let lim = RateLimiter::new(4 * 1024 * 1024);
        lim.acquire(4 * 1024 * 1024);
        let start = Instant::now();
        lim.acquire(1024 * 1024);
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(150), "elapsed {elapsed:?}");
        assert!(elapsed < Duration::from_millis(800), "elapsed {elapsed:?}");
    }

    #[test]
    fn retune_releases_waiters() {
        let lim = Arc::new(RateLimiter::new(1024));
        let start = Instant::now();
        lim.acquire(8 * 1024);
        assert!(start.elapsed() < Duration::from_secs(30));
        lim.set_limit(0);
        assert!(lim.is_unlimited());
        let start = Instant::now();
        lim.acquire(10 * 1024 * 1024);
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn throttle_combines_both_levels() {
        let global = Arc::new(RateLimiter::new(0));
        let task = Arc::new(RateLimiter::new(1024 * 1024));
        let throttle = Throttle::new(global, task);
        let start = Instant::now();
        throttle.acquire(1024 * 1024);
        throttle.acquire(256 * 1024);
        assert!(start.elapsed() >= Duration::from_millis(100));
        let unlimited = Throttle::unlimited();
        let start = Instant::now();
        unlimited.acquire(64 * 1024 * 1024);
        assert!(start.elapsed() < Duration::from_millis(100));
    }
}
