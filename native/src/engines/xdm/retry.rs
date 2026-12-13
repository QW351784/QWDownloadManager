//! 上游 `downloaders/Models.kt` 的 `DownloadError` 与 `util/RetryPolicy.kt` /
//! `util/HeaderUtils.kt` 的重试判定逐行移植。

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 上游 `DownloadError`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadError {
    NetworkError,
    InvalidResponse,
    SessionExpired,
    LinkExpired,
    DiskSpaceError,
    InternalError,
    ResumeNotSupported,
    MuxError,
    TlsError,
    DecryptionError,
    OutputWriteError,
    Cancelled,
    ServerBusy,
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

/// 上游 `Trouble`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    Server,
    Refused,
    OtherLink,
    Network,
}

/// 上游 `RetryTimings`，默认值与上游一致。
#[derive(Clone, Copy, Debug)]
pub struct RetryTimings {
    pub stall_ms: i64,
    pub budget_ms: i64,
    pub max_wait_ms: i64,
    pub first_backoff_ms: i64,
    pub max_backoff_ms: i64,
    pub step_ms: i64,
}

impl Default for RetryTimings {
    fn default() -> Self {
        Self {
            stall_ms: 15_000,
            budget_ms: 5 * 60_000,
            max_wait_ms: 5 * 60_000,
            first_backoff_ms: 1_000,
            max_backoff_ms: 10_000,
            step_ms: 200,
        }
    }
}

/// 上游 `RetryDecision`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryDecision {
    Wait { ms: i64 },
    GiveUp(DownloadError),
}

/// 上游 `isLinkExpiredStatus`：403/410/419/440/498，或非登录挑战的 401。
pub fn is_link_expired_status(code: i32, www_authenticate: Option<&str>) -> bool {
    match code {
        403 | 410 | 419 | 440 | 498 => true,
        401 => {
            let challenge = www_authenticate.unwrap_or("").to_ascii_lowercase();
            !(challenge.contains("basic")
                || challenge.contains("ntlm")
                || challenge.contains("negotiate"))
        }
        _ => false,
    }
}

/// 上游 `RetryPolicy.classify`。
pub fn classify(
    code: i32,
    www_authenticate: Option<&str>,
    has_retry_after: bool,
    not_found_is_refusal: bool,
) -> Option<Trouble> {
    if code == 401 {
        let challenge = www_authenticate.unwrap_or("").to_ascii_lowercase();
        if challenge.contains("basic")
            || challenge.contains("ntlm")
            || challenge.contains("negotiate")
        {
            return None;
        }
    }
    if (500..=599).contains(&code) || matches!(code, 408 | 413 | 425 | 429) {
        return Some(Trouble::Server);
    }
    if is_link_expired_status(code, www_authenticate) || (not_found_is_refusal && code == 404) {
        return Some(if has_retry_after {
            Trouble::Server
        } else {
            Trouble::Refused
        });
    }
    Some(Trouble::OtherLink)
}

/// 上游 `RetryPolicy.retryAfterMs`：delta-seconds 或 HTTP 日期。
pub fn retry_after_ms(value: Option<&str>, now_millis: i64) -> Option<i64> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(seconds) = value.parse::<i64>() {
        return if seconds > 0 {
            Some(seconds * 1000)
        } else {
            None
        };
    }
    let date = httpdate::parse_http_date(value).ok()?;
    let millis = date.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64;
    let delta = millis - now_millis;
    (delta > 0).then_some(delta)
}

fn current_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 上游 `DownloadClock`：所有分片共享的“最后一次收到数据”时间。
pub struct DownloadClock {
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    run_start: AtomicI64,
    last_data: AtomicI64,
}

impl std::fmt::Debug for DownloadClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadClock")
            .field("run_start", &self.run_start.load(Ordering::SeqCst))
            .field("last_data", &self.last_data.load(Ordering::SeqCst))
            .finish()
    }
}

impl Default for DownloadClock {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadClock {
    pub fn new() -> Self {
        Self::with_now(Arc::new(current_millis))
    }

    pub fn with_now(now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        let start = now();
        Self {
            now,
            run_start: AtomicI64::new(start),
            last_data: AtomicI64::new(i64::MIN),
        }
    }

    pub fn start_run(&self) {
        self.run_start.store((self.now)(), Ordering::SeqCst);
    }

    pub fn on_data(&self) {
        self.last_data.store((self.now)(), Ordering::SeqCst);
    }

    pub fn quiet_for(&self) -> i64 {
        (self.now)()
            - self
                .run_start
                .load(Ordering::SeqCst)
                .max(self.last_data.load(Ordering::SeqCst))
    }

    pub fn stalled(&self, timings: &RetryTimings) -> bool {
        self.quiet_for() >= timings.stall_ms
    }
}

/// 上游 `PartRetry`：每个分片线程独立的重试状态。
pub struct PartRetry {
    clock: Arc<DownloadClock>,
    max_retries: u32,
    timings: RetryTimings,
    failures: u32,
    counted: u32,
    random_state: u64,
}

impl PartRetry {
    pub fn new(clock: Arc<DownloadClock>, max_retries: u32, timings: RetryTimings) -> Self {
        Self {
            clock,
            max_retries,
            timings,
            failures: 0,
            counted: 0,
            random_state: 0x9e3779b97f4a7c15,
        }
    }

    /// 分片收到数据：退避和计数都归零。
    pub fn on_data(&mut self) {
        self.failures = 0;
        self.counted = 0;
    }

    pub fn next(&mut self, trouble: Trouble, retry_after_ms: Option<i64>) -> RetryDecision {
        let quiet = self.clock.quiet_for();
        let stalled = quiet >= self.timings.stall_ms;
        let wait = retry_after_ms
            .map(|ms| ms.min(self.timings.max_wait_ms))
            .unwrap_or_else(|| self.backoff());
        match trouble {
            Trouble::Server => {
                let left = self.timings.budget_ms - quiet;
                if left <= 0 {
                    return RetryDecision::GiveUp(DownloadError::ServerBusy);
                }
                if stalled && retry_after_ms.is_some_and(|ms| ms > left) {
                    return RetryDecision::GiveUp(DownloadError::ServerBusy);
                }
                RetryDecision::Wait {
                    ms: wait.min(left).max(1),
                }
            }
            Trouble::Refused => {
                if stalled {
                    RetryDecision::GiveUp(DownloadError::LinkExpired)
                } else {
                    RetryDecision::Wait { ms: wait }
                }
            }
            Trouble::OtherLink => {
                if stalled {
                    RetryDecision::GiveUp(DownloadError::InvalidResponse)
                } else {
                    RetryDecision::Wait { ms: wait }
                }
            }
            Trouble::Network => {
                if stalled {
                    self.counted += 1;
                    if self.counted > self.max_retries {
                        return RetryDecision::GiveUp(DownloadError::NetworkError);
                    }
                }
                RetryDecision::Wait { ms: wait }
            }
        }
    }

    /// 1、2、4、8，然后 10 秒封顶，再加最多四分之一抖动。
    pub fn backoff(&mut self) -> i64 {
        let base = self
            .timings
            .first_backoff_ms
            .saturating_mul(1i64 << self.failures.min(20))
            .min(self.timings.max_backoff_ms);
        self.failures = self.failures.saturating_add(1);
        self.random_state = self
            .random_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let jitter = (self.random_state % (base as u64 / 4 + 1)) as i64;
        base + jitter
    }

    /// 上游 `RetryPolicy.sleep`：按 `step_ms` 分片休眠，随时可取消。
    pub fn sleep(&self, ms: i64, cancelled: impl Fn() -> bool) -> bool {
        let deadline = current_millis() + ms;
        loop {
            if cancelled() {
                return false;
            }
            let left = deadline - current_millis();
            if left <= 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(
                left.min(self.timings.step_ms).max(1) as u64
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicI64;

    fn fake_clock(now: Arc<AtomicI64>) -> Arc<DownloadClock> {
        Arc::new(DownloadClock::with_now(Arc::new(move || {
            now.load(Ordering::SeqCst)
        })))
    }

    #[test]
    fn classifies_server_refused_and_login_challenges() {
        assert_eq!(classify(503, None, false, false), Some(Trouble::Server));
        assert_eq!(classify(429, None, false, false), Some(Trouble::Server));
        assert_eq!(classify(403, None, false, false), Some(Trouble::Refused));
        assert_eq!(
            classify(403, None, true, false),
            Some(Trouble::Server),
            "Retry-After 让拒绝变成忙碌"
        );
        assert_eq!(classify(401, Some("Basic realm=x"), false, false), None);
        assert_eq!(
            classify(401, Some("Bearer"), false, false),
            Some(Trouble::Refused)
        );
        assert_eq!(classify(404, None, false, true), Some(Trouble::Refused));
    }

    #[test]
    fn retry_after_parses_seconds_and_http_date() {
        assert_eq!(retry_after_ms(Some("3"), 0), Some(3000));
        assert_eq!(retry_after_ms(Some("0"), 0), None);
        assert_eq!(retry_after_ms(Some(""), 0), None);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let date = httpdate::fmt_http_date(now + Duration::from_secs(20));
        assert_eq!(retry_after_ms(Some(&date), 1_000_000_000), Some(20_000));
    }

    #[test]
    fn backoff_grows_and_caps() {
        let now = Arc::new(AtomicI64::new(0));
        let mut retry = PartRetry::new(fake_clock(now), 3, RetryTimings::default());
        let first = retry.backoff();
        let second = retry.backoff();
        assert!(first >= 1000 && first <= 1250);
        assert!(second >= 2000 && second <= 2500);
        for _ in 0..30 {
            retry.backoff();
        }
        let capped = retry.backoff();
        assert!(capped >= 10_000 && capped <= 12_500);
    }

    #[test]
    fn server_budget_and_network_counts_follow_stall() {
        let now = Arc::new(AtomicI64::new(0));
        let mut retry = PartRetry::new(fake_clock(now.clone()), 2, RetryTimings::default());
        assert_eq!(
            retry.next(Trouble::Server, Some(1_000)),
            RetryDecision::Wait { ms: 1000 }
        );

        now.store(20_000, Ordering::SeqCst);
        assert!(matches!(
            retry.next(Trouble::Network, None),
            RetryDecision::Wait { .. }
        ));
        assert!(matches!(
            retry.next(Trouble::Network, None),
            RetryDecision::Wait { .. }
        ));
        assert_eq!(
            retry.next(Trouble::Network, None),
            RetryDecision::GiveUp(DownloadError::NetworkError)
        );
        assert_eq!(
            retry.next(Trouble::Refused, None),
            RetryDecision::GiveUp(DownloadError::LinkExpired)
        );
    }
}
