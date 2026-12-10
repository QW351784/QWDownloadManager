//! Gopeed HTTP 重试策略，逐行对应上游 `internal/protocol/http/retry_policy.go`。
//!
//! 每个连接有自己的配额与退避；对端成功会重置所有未完成连接的配额，只有
//! 全部连接都用尽且没有健康/在途请求时，策略才判定本次尝试失败。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const DEFAULT_MAX_RETRIES: i32 = 5;
pub const MAX_RETRY_DELAY_STEPS: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryState {
    /// 请求即将发出、等响应头，或在等退避；尚未失败，也还不健康。
    Pending,
    /// 最近一次请求拿到有效 200/206，正在下载。
    Healthy,
    /// 最近一次请求失败且本连接配额已用尽，等对端成功来重置。
    Spent,
}

#[derive(Clone, Copy, Debug, Default)]
struct RetryMember {
    state: Option<RetryState>,
    used: i32,
    failures: i32,
}

impl RetryMember {
    fn state(&self) -> RetryState {
        self.state.unwrap_or(RetryState::Pending)
    }
}

struct RetryInner {
    members: HashMap<u64, RetryMember>,
    exhausted: bool,
}

/// `next` 的结果：等待多久，或本次尝试已无法恢复。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryOutcome {
    Delay(Duration),
    GiveUp,
}

pub struct RetryPolicy {
    max_retries: i32,
    unit: Duration,
    max_delay: Duration,
    /// Resolve 响应仍在后台读取时，视为任务仍有健康下载。
    streaming: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    inner: Mutex<RetryInner>,
    changed: Condvar,
}

impl RetryPolicy {
    pub fn new(
        max_retries: i32,
        unit: Duration,
        max_delay: Duration,
        streaming: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Self {
        let unit = if unit.is_zero() {
            Duration::from_secs(1)
        } else {
            unit
        };
        let max_delay = if max_delay < unit { unit } else { max_delay };
        Self {
            max_retries,
            unit,
            max_delay,
            streaming,
            inner: Mutex::new(RetryInner {
                members: HashMap::new(),
                exhausted: false,
            }),
            changed: Condvar::new(),
        }
    }

    /// 第 n 次重试的等待：n 个 unit，封顶 max_delay。
    pub fn delay_for(&self, n: i32) -> Duration {
        let n = n.max(1) as u32;
        let limit = (self.max_delay.as_nanos() / self.unit.as_nanos()) as u32;
        if n > limit {
            return self.max_delay;
        }
        (self.unit * n).min(self.max_delay)
    }

    fn notify(&self) {
        self.changed.notify_all();
    }

    pub fn join(&self, id: u64) {
        let mut inner = self.inner.lock().unwrap();
        let member = inner.members.entry(id).or_default();
        member.state = Some(RetryState::Pending);
        self.notify();
    }

    pub fn leave(&self, id: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner.members.remove(&id).is_some() {
            self.notify();
        }
    }

    /// 连接开始发新请求（例如啃完自己的块后接管别人的块）。
    pub fn attempt(&self, id: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(member) = inner.members.get_mut(&id) {
            if member.state() != RetryState::Pending {
                member.state = Some(RetryState::Pending);
                self.notify();
            }
        }
    }

    /// 有效 200/206：重置所有未完成连接的配额。
    pub fn success(&self, id: u64) {
        let mut inner = self.inner.lock().unwrap();
        let exhausted = inner.exhausted;
        let member = inner.members.entry(id).or_default();
        member.state = Some(RetryState::Healthy);
        member.failures = 0;
        if !exhausted {
            for other in inner.members.values_mut() {
                other.used = 0;
                if other.state() == RetryState::Spent {
                    other.state = Some(RetryState::Pending);
                }
            }
        }
        self.notify();
    }

    /// 记录一次失败并决定是否/多久后重试。
    ///
    /// 当本连接配额用尽但还有对端可能恢复任务时，会阻塞等待对端成功；
    /// `cancelled` 置位后立即返回 `GiveUp`。
    pub fn next(&self, id: u64, cancelled: &AtomicBool) -> RetryOutcome {
        let mut inner = self.inner.lock().unwrap();
        {
            let member = inner.members.entry(id).or_default();
            member.failures += 1;
            // 本连接已不健康，不能给自己作证。
            member.state = Some(RetryState::Spent);
        }
        if inner.exhausted {
            return RetryOutcome::GiveUp;
        }

        let healthy = self.any_healthy(&inner);
        let (failures, pending) = {
            let member = inner.members.entry(id).or_default();
            if healthy {
                // 对端在推进，这次重试免费。
                member.state = Some(RetryState::Pending);
            } else if self.max_retries < 0 || member.used < self.max_retries {
                member.used += 1;
                member.state = Some(RetryState::Pending);
            }
            (member.failures, member.state() == RetryState::Pending)
        };
        self.notify();
        if pending {
            return RetryOutcome::Delay(self.delay_for(failures));
        }

        // 配额用尽：等对端成功重置，或等最后一个可能恢复的请求退出。
        loop {
            if inner.exhausted {
                return RetryOutcome::GiveUp;
            }
            if inner.members.get(&id).map(RetryMember::state) == Some(RetryState::Pending) {
                let failures = inner.members.get(&id).map(|m| m.failures).unwrap_or(1);
                return RetryOutcome::Delay(self.delay_for(failures));
            }
            if !self.recoverable(&inner) {
                inner.exhausted = true;
                self.notify();
                return RetryOutcome::GiveUp;
            }
            if cancelled.load(Ordering::SeqCst) {
                return RetryOutcome::GiveUp;
            }
            let (guard, _) = self
                .changed
                .wait_timeout(inner, Duration::from_millis(100))
                .expect("retry policy mutex poisoned");
            inner = guard;
            if cancelled.load(Ordering::SeqCst) {
                return RetryOutcome::GiveUp;
            }
        }
    }

    /// 测试与诊断用：当前成员状态。
    pub fn state_of(&self, id: u64) -> Option<RetryState> {
        self.inner
            .lock()
            .unwrap()
            .members
            .get(&id)
            .map(RetryMember::state)
    }

    /// 测试与诊断用：本连接已计入配额的重试次数。
    pub fn used_of(&self, id: u64) -> i32 {
        self.inner
            .lock()
            .unwrap()
            .members
            .get(&id)
            .map(|m| m.used)
            .unwrap_or(0)
    }

    fn recoverable(&self, inner: &RetryInner) -> bool {
        self.any_healthy(inner)
            || inner
                .members
                .values()
                .any(|m| m.state() == RetryState::Pending)
    }

    fn any_healthy(&self, inner: &RetryInner) -> bool {
        if inner
            .members
            .values()
            .any(|m| m.state() == RetryState::Healthy)
        {
            return true;
        }
        self.streaming.as_ref().map(|f| f()).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    fn policy(max: i32, unit_ms: u64) -> Arc<RetryPolicy> {
        Arc::new(RetryPolicy::new(
            max,
            Duration::from_millis(unit_ms),
            Duration::from_millis(unit_ms * MAX_RETRY_DELAY_STEPS as u64),
            None,
        ))
    }

    #[test]
    fn delay_backs_off_linearly_and_caps() {
        let p = policy(5, 10);
        assert_eq!(p.delay_for(1), Duration::from_millis(10));
        assert_eq!(p.delay_for(3), Duration::from_millis(30));
        assert_eq!(p.delay_for(5), Duration::from_millis(50));
        assert_eq!(p.delay_for(9), Duration::from_millis(50));
        assert_eq!(p.delay_for(0), Duration::from_millis(10));
    }

    #[test]
    fn healthy_peer_makes_retry_free() {
        let p = policy(1, 10);
        p.join(1);
        p.success(1);
        p.join(2);
        p.attempt(2);
        assert!(matches!(
            p.next(2, &AtomicBool::new(false)),
            RetryOutcome::Delay(_)
        ));
        assert_eq!(p.used_of(2), 0, "对端健康时不应扣本连接配额");
    }

    #[test]
    fn success_resets_spent_member() {
        let p = policy(0, 10);
        p.join(1);
        p.join(2);
        let worker = {
            let p = p.clone();
            thread::spawn(move || p.next(2, &AtomicBool::new(false)))
        };
        // 2 号配额用尽，但 1 号仍在途，所以阻塞等待；1 号成功后重置。
        thread::sleep(Duration::from_millis(60));
        p.success(1);
        let outcome = worker.join().unwrap();
        assert!(matches!(outcome, RetryOutcome::Delay(_)));
    }

    #[test]
    fn exhausted_when_nothing_can_recover() {
        let p = policy(0, 10);
        p.join(1);
        assert_eq!(p.next(1, &AtomicBool::new(false)), RetryOutcome::GiveUp);
        assert!(p.inner.lock().unwrap().exhausted);
    }

    #[test]
    fn cancellation_ends_wait() {
        let p = policy(0, 10);
        p.join(1);
        p.join(2);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker = {
            let p = p.clone();
            let cancelled = cancelled.clone();
            thread::spawn(move || {
                let started = Instant::now();
                let outcome = p.next(2, &cancelled);
                (outcome, started.elapsed())
            })
        };
        thread::sleep(Duration::from_millis(60));
        cancelled.store(true, Ordering::SeqCst);
        let (outcome, elapsed) = worker.join().unwrap();
        assert_eq!(outcome, RetryOutcome::GiveUp);
        assert!(elapsed < Duration::from_secs(1));
    }
}
