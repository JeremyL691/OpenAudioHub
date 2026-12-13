//! Per-provider outbound AIMD concurrency control, token-bucket RPM pacing, and upstream
//! rate-limit header parsing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;
use tokio::sync::Notify;

/// Maximum rate-limit cooldown waited inline before deferring the job back to the queue.
pub const MAX_INLINE_COOLDOWN: Duration = Duration::from_secs(120);
/// Consecutive successful requests required before increasing concurrency by one (AIMD).
const RECOVERY_SUCCESS_STREAK: u32 = 4;
/// Upper sanity bound on parsed upstream rate-limit headers (24 hours).
const MAX_PARSED_RETRY_AFTER_MS: u64 = 86_400_000;

/// Shared abort handle coordinating circuit-breaking across concurrent chunks of one job.
#[derive(Default)]
pub struct AbortHandle {
    tripped: AtomicBool,
    notify: Notify,
}

impl AbortHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trip(&self) {
        if !self.tripped.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::SeqCst)
    }

    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }
}

/// Why acquiring a send slot did not proceed.
#[derive(Debug, PartialEq, Eq)]
pub enum AcquireError {
    /// The job's circuit breaker or cancel handle tripped while waiting.
    Aborted,
    /// Global provider cooldown exceeds the inline wait budget, so the job should defer.
    LongCooldown(Duration),
}

/// Shared outbound rate-control state for one configured provider (`provider_id`).
pub struct ProviderLimiter {
    inner: Mutex<LimiterState>,
    notify: Notify,
}

struct LimiterState {
    max_concurrency: usize,
    current_concurrency: usize,
    in_flight: usize,
    consecutive_successes: u32,
    consecutive_429s: u32,
    cooldown_until: Option<Instant>,
    max_rpm: Option<u32>,
    tokens: f64,
    last_refill: Instant,
}

/// RAII concurrency slot. Dropping releases the slot and wakes waiting callers.
pub struct RatePermit {
    limiter: Arc<ProviderLimiter>,
}

impl Drop for RatePermit {
    fn drop(&mut self) {
        let mut st = self.limiter.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight = st.in_flight.saturating_sub(1);
        drop(st);
        self.limiter.notify.notify_waiters();
    }
}

impl ProviderLimiter {
    pub fn new(max_concurrency: usize, max_rpm: Option<u32>) -> Arc<Self> {
        let max_c = max_concurrency.max(1);
        let initial_tokens = max_rpm.map_or(0.0, |rpm| (rpm.min(max_c as u32)).max(1) as f64);
        Arc::new(Self {
            inner: Mutex::new(LimiterState {
                max_concurrency: max_c,
                current_concurrency: max_c,
                in_flight: 0,
                consecutive_successes: 0,
                consecutive_429s: 0,
                cooldown_until: None,
                max_rpm,
                tokens: initial_tokens,
                last_refill: Instant::now(),
            }),
            notify: Notify::new(),
        })
    }

    /// Updates profile ceilings without clearing an active cooldown or exceeding the new cap.
    pub fn update_limits(&self, max_concurrency: usize, max_rpm: Option<u32>) {
        let max_c = max_concurrency.max(1);
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.max_concurrency = max_c;
        if st.current_concurrency > max_c {
            st.current_concurrency = max_c;
        }
        if st.max_rpm != max_rpm {
            st.max_rpm = max_rpm;
            st.tokens = max_rpm.map_or(0.0, |rpm| (rpm.min(max_c as u32)).max(1) as f64);
            st.last_refill = Instant::now();
        }
        drop(st);
        self.notify.notify_waiters();
    }

    /// True when a global provider cooldown is currently active.
    pub fn is_cooling_down(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.cooldown_until
            .is_some_and(|until| until > Instant::now())
    }

    #[cfg(test)]
    pub fn current_concurrency(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_concurrency
    }

    #[cfg(test)]
    pub fn remaining_cooldown(&self) -> Option<Duration> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let until = st.cooldown_until?;
        until.checked_duration_since(Instant::now())
    }

    /// Records a 429 rate-limit response: halves concurrency down to 1, drains token burst, and
    /// extends global `cooldown_until` monotonically across all in-flight chunks for this provider.
    /// Returns the effective remaining cooldown duration.
    pub fn on_rate_limit(&self, retry_after: Option<Duration>) -> Duration {
        let now = Instant::now();
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.consecutive_successes = 0;
        st.consecutive_429s = st.consecutive_429s.saturating_add(1);
        st.current_concurrency = (st.current_concurrency / 2).max(1);

        let backoff = match retry_after {
            Some(d) if d > Duration::ZERO => d,
            _ => {
                let exp = 2u64
                    .saturating_mul(1u64 << st.consecutive_429s.clamp(1, 7).saturating_sub(1))
                    .min(MAX_INLINE_COOLDOWN.as_secs());
                Duration::from_secs(exp)
            }
        };
        let target = now + backoff;
        let effective_until = match st.cooldown_until {
            Some(existing) if existing > target => existing,
            _ => target,
        };
        st.cooldown_until = Some(effective_until);
        st.tokens = 0.0;
        st.last_refill = effective_until;
        let remaining = effective_until.saturating_duration_since(now);
        drop(st);
        self.notify.notify_waiters();
        remaining
    }

    /// Records a successful response. After a streak of successes, linearly grows concurrency
    /// back up to the profile ceiling.
    pub fn on_success(&self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.consecutive_429s = 0;
        if st.current_concurrency < st.max_concurrency {
            st.consecutive_successes = st.consecutive_successes.saturating_add(1);
            if st.consecutive_successes >= RECOVERY_SUCCESS_STREAK {
                st.current_concurrency = (st.current_concurrency + 1).min(st.max_concurrency);
                st.consecutive_successes = 0;
                drop(st);
                self.notify.notify_waiters();
            }
        } else {
            st.consecutive_successes = 0;
        }
    }

    /// Waits for global cooldown, RPM token availability, and a dynamic concurrency slot.
    /// Returns immediately if `abort` trips or if global cooldown exceeds `max_inline_cooldown`.
    pub async fn acquire(
        self: &Arc<Self>,
        abort: &AbortHandle,
        max_inline_cooldown: Duration,
    ) -> Result<RatePermit, AcquireError> {
        loop {
            // Register both wait handles BEFORE checking abort/limiter state so no permit drop,
            // cooldown change, or abort trip between state inspection and awaiting can be lost.
            let aborted = abort.notified();
            tokio::pin!(aborted);
            aborted.as_mut().enable();

            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if abort.is_tripped() {
                return Err(AcquireError::Aborted);
            }

            let wait_or_slot = {
                let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();

                if let Some(until) = st.cooldown_until {
                    if until > now {
                        let rem = until - now;
                        if rem > max_inline_cooldown {
                            return Err(AcquireError::LongCooldown(rem));
                        }
                        Err(Some(rem))
                    } else {
                        st.cooldown_until = None;
                        try_take_slot(&mut st, now)
                    }
                } else {
                    try_take_slot(&mut st, now)
                }
            };

            match wait_or_slot {
                Ok(()) => {
                    return Ok(RatePermit {
                        limiter: Arc::clone(self),
                    });
                }
                Err(Some(delay)) => {
                    let sleep_for = delay.min(Duration::from_secs(1));
                    tokio::select! {
                        biased;
                        () = &mut aborted => return Err(AcquireError::Aborted),
                        () = &mut notified => {}
                        () = tokio::time::sleep(sleep_for) => {}
                    }
                }
                Err(None) => {
                    tokio::select! {
                        biased;
                        () = &mut aborted => return Err(AcquireError::Aborted),
                        () = &mut notified => {}
                    }
                }
            }
        }
    }
}

/// Attempts to consume an RPM token and reserve a concurrency slot.
/// `Ok(())` reserves the slot; `Err(Some(d))` asks the caller to wait for token refill;
/// `Err(None)` asks the caller to wait for a concurrency permit notification.
fn try_take_slot(st: &mut LimiterState, now: Instant) -> Result<(), Option<Duration>> {
    if st.in_flight >= st.current_concurrency {
        return Err(None);
    }
    if let Some(rpm) = st.max_rpm.filter(|&r| r > 0) {
        let rate_per_sec = f64::from(rpm) / 60.0;
        let capacity = (rpm.min(st.current_concurrency.max(1) as u32)).max(1) as f64;
        if now > st.last_refill {
            let elapsed = (now - st.last_refill).as_secs_f64();
            st.tokens = (st.tokens + elapsed * rate_per_sec).min(capacity);
            st.last_refill = now;
        }
        if st.tokens < 1.0 {
            let wait_secs = (1.0 - st.tokens) / rate_per_sec;
            return Err(Some(Duration::from_secs_f64(wait_secs.max(0.01))));
        }
        st.tokens -= 1.0;
    }
    st.in_flight += 1;
    Ok(())
}

/// Process-wide shared rate limiters keyed by `provider_id`.
static REGISTRY: LazyLock<Mutex<HashMap<String, Arc<ProviderLimiter>>>> =
    LazyLock::new(Default::default);

/// Returns the shared outbound rate limiter for `provider_id`, initializing or updating its
/// profile limits.
pub fn for_provider(
    provider_id: &str,
    max_concurrency: usize,
    max_rpm: Option<u32>,
) -> Arc<ProviderLimiter> {
    let mut map = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(provider_id) {
        existing.update_limits(max_concurrency, max_rpm);
        return Arc::clone(existing);
    }
    let limiter = ProviderLimiter::new(max_concurrency, max_rpm);
    map.insert(provider_id.to_owned(), Arc::clone(&limiter));
    limiter
}

/// Parses upstream rate-limit headers (`Retry-After`, `x-ratelimit-reset-requests`,
/// `x-ratelimit-reset-tokens`) into a wait duration in milliseconds.
pub fn parse_retry_after_headers(headers: &HeaderMap) -> Option<u64> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    parse_retry_after_headers_at(headers, now_secs)
}

/// Deterministic header parser taking the current Unix timestamp in seconds.
pub fn parse_retry_after_headers_at(headers: &HeaderMap, now_unix_secs: i64) -> Option<u64> {
    // Retry-After is the authoritative RFC 9110 delay when present.
    if let Some(val) = headers.get("retry-after").and_then(|h| h.to_str().ok())
        && let Some(ms) = parse_retry_after_value(val, now_unix_secs)
    {
        return Some(ms.min(MAX_PARSED_RETRY_AFTER_MS));
    }

    let mut max_reset: Option<u64> = None;
    for name in ["x-ratelimit-reset-requests", "x-ratelimit-reset-tokens"] {
        if let Some(val) = headers.get(name).and_then(|h| h.to_str().ok())
            && let Some(ms) = parse_duration_or_seconds_ms(val, now_unix_secs)
        {
            let clamped = ms.min(MAX_PARSED_RETRY_AFTER_MS);
            max_reset = Some(max_reset.map_or(clamped, |prev| prev.max(clamped)));
        }
    }
    max_reset
}

/// Parses a `Retry-After` header value: numeric seconds, Go-style duration, or IMF-fixdate HTTP date.
pub fn parse_retry_after_value(raw: &str, now_unix_secs: i64) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(ms) = parse_duration_or_seconds_ms(trimmed, now_unix_secs) {
        return Some(ms);
    }
    parse_http_date_delta_ms(trimmed, now_unix_secs)
}

/// Parses a Go-style duration (`500ms`, `12s`, `1m30s`, `2m59.5s`, `1h2m3s`), plain seconds
/// (`12`, `1.5`), or a Unix epoch timestamp (`> 1_000_000_000`) into milliseconds.
pub fn parse_duration_or_seconds_ms(raw: &str, now_unix_secs: i64) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(num) = s.parse::<f64>()
        && num.is_finite()
        && num >= 0.0
    {
        if num > 1_000_000_000.0 {
            let delta = (num as i64).saturating_sub(now_unix_secs).max(0) as u64;
            return Some(delta.saturating_mul(1000));
        }
        return Some((num * 1000.0).ceil() as u64);
    }

    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_ms = 0.0f64;
    let mut matched = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let num_start = i;
        let mut saw_dot = false;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || (!saw_dot && bytes[i] == b'.')) {
            if bytes[i] == b'.' {
                saw_dot = true;
            }
            i += 1;
        }
        if i == num_start {
            return None;
        }
        let value: f64 = s[num_start..i].parse().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = s[unit_start..i].to_ascii_lowercase();
        let factor = match unit.as_str() {
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            "d" => 86_400_000.0,
            _ => return None,
        };
        total_ms += value * factor;
        matched = true;
    }
    matched.then_some(total_ms.ceil().min(MAX_PARSED_RETRY_AFTER_MS as f64) as u64)
}

/// Parses an RFC 9110 IMF-fixdate (`Wed, 21 Oct 2015 07:28:00 GMT`) into milliseconds from `now_unix_secs`.
fn parse_http_date_delta_ms(raw: &str, now_unix_secs: i64) -> Option<u64> {
    let dt =
        time::OffsetDateTime::parse(raw.trim(), &time::format_description::well_known::Rfc2822)
            .ok()?;
    let delta_secs = dt.unix_timestamp().saturating_sub(now_unix_secs).max(0) as u64;
    Some(delta_secs.saturating_mul(1000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn parses_retry_after_and_ratelimit_reset_headers() {
        let now = 1_700_000_000i64; // 2023-11-14T22:13:20Z

        let mut h = HeaderMap::new();
        h.insert("retry-after", HeaderValue::from_static("12"));
        assert_eq!(parse_retry_after_headers_at(&h, now), Some(12_000));

        let mut h = HeaderMap::new();
        h.insert("retry-after", HeaderValue::from_static("1.5"));
        assert_eq!(parse_retry_after_headers_at(&h, now), Some(1_500));

        // 45 seconds after `now` (2023-11-14T22:14:05 GMT)
        let mut h = HeaderMap::new();
        h.insert(
            "retry-after",
            HeaderValue::from_static("Tue, 14 Nov 2023 22:14:05 GMT"),
        );
        assert_eq!(parse_retry_after_headers_at(&h, now), Some(45_000));

        let mut h = HeaderMap::new();
        h.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("12s"),
        );
        h.insert(
            "x-ratelimit-reset-tokens",
            HeaderValue::from_static("1m30s"),
        );
        assert_eq!(parse_retry_after_headers_at(&h, now), Some(90_000));

        let mut h = HeaderMap::new();
        h.insert(
            "x-ratelimit-reset-tokens",
            HeaderValue::from_static("500ms"),
        );
        assert_eq!(parse_retry_after_headers_at(&h, now), Some(500));

        let mut h = HeaderMap::new();
        h.insert("x-ratelimit-reset-requests", HeaderValue::from_static("7"));
        assert_eq!(parse_retry_after_headers_at(&h, now), Some(7_000));
    }

    #[test]
    fn aimd_halves_concurrency_on_429_and_recovers_linearly() {
        let limiter = ProviderLimiter::new(4, None);
        assert_eq!(limiter.current_concurrency(), 4);

        let wait = limiter.on_rate_limit(Some(Duration::from_secs(5)));
        assert!(wait >= Duration::from_secs(4));
        assert_eq!(limiter.current_concurrency(), 2);

        limiter.on_rate_limit(Some(Duration::from_secs(10)));
        assert_eq!(limiter.current_concurrency(), 1);
        // Global cooldown stays at least the longer duration.
        assert!(limiter.remaining_cooldown().unwrap() >= Duration::from_secs(9));

        // Additional 429 never drops below 1.
        limiter.on_rate_limit(Some(Duration::from_secs(3)));
        assert_eq!(limiter.current_concurrency(), 1);
        // Shorter retry-after does not shrink an active longer cooldown.
        assert!(limiter.remaining_cooldown().unwrap() >= Duration::from_secs(8));

        // Linear recovery after RECOVERY_SUCCESS_STREAK successes.
        for _ in 0..RECOVERY_SUCCESS_STREAK - 1 {
            limiter.on_success();
            assert_eq!(limiter.current_concurrency(), 1);
        }
        limiter.on_success();
        assert_eq!(limiter.current_concurrency(), 2);
        for _ in 0..RECOVERY_SUCCESS_STREAK {
            limiter.on_success();
        }
        assert_eq!(limiter.current_concurrency(), 3);
    }

    #[tokio::test]
    async fn global_cooldown_blocks_sibling_chunks_and_defers_when_over_budget() {
        let limiter = ProviderLimiter::new(3, None);
        let abort = AbortHandle::new();

        // Short cooldown delays sibling acquire until it expires.
        limiter.on_rate_limit(Some(Duration::from_millis(80)));
        let start = Instant::now();
        let permit = limiter
            .acquire(&abort, Duration::from_secs(5))
            .await
            .expect("acquires after short cooldown");
        assert!(start.elapsed() >= Duration::from_millis(70));
        drop(permit);

        // Long cooldown exceeds inline budget -> returns LongCooldown immediately.
        limiter.on_rate_limit(Some(Duration::from_secs(300)));
        let start = Instant::now();
        let err = limiter
            .acquire(&abort, Duration::from_secs(120))
            .await
            .err()
            .expect("long cooldown should defer");
        assert!(start.elapsed() < Duration::from_millis(50));
        assert!(matches!(err, AcquireError::LongCooldown(d) if d >= Duration::from_secs(299)));
    }

    #[tokio::test]
    async fn abort_handle_wakes_waiting_acquire_immediately() {
        let limiter = ProviderLimiter::new(1, None);
        let abort = Arc::new(AbortHandle::new());
        let _held = limiter
            .acquire(&abort, Duration::from_secs(10))
            .await
            .expect("first slot");

        let limiter_wait = Arc::clone(&limiter);
        let abort_wait = Arc::clone(&abort);
        let waiter = tokio::spawn(async move {
            limiter_wait
                .acquire(&abort_wait, Duration::from_secs(10))
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        abort.trip();
        let res = waiter.await.unwrap();
        assert!(matches!(res, Err(AcquireError::Aborted)));
    }

    #[tokio::test]
    async fn token_bucket_paces_requests_according_to_rpm() {
        // 600 RPM = 10 requests/sec = 100 ms per token; initial burst for concurrency 1 is 1 token.
        let limiter = ProviderLimiter::new(1, Some(600));
        let abort = AbortHandle::new();

        let first = limiter
            .acquire(&abort, Duration::from_secs(5))
            .await
            .expect("first token immediate");
        drop(first);

        let start = Instant::now();
        let second = limiter
            .acquire(&abort, Duration::from_secs(5))
            .await
            .expect("second token after refill");
        drop(second);
        assert!(
            start.elapsed() >= Duration::from_millis(75),
            "expected RPM token pacing delay, got {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn acquire_never_misses_permit_drop_wakeup_under_contention() {
        let limiter = ProviderLimiter::new(1, None);
        let abort = Arc::new(AbortHandle::new());

        for _ in 0..64 {
            let held = limiter
                .acquire(&abort, Duration::from_secs(5))
                .await
                .expect("acquire slot");
            let lim = Arc::clone(&limiter);
            let ab = Arc::clone(&abort);
            let waiter =
                tokio::spawn(async move { lim.acquire(&ab, Duration::from_secs(5)).await });
            // Drop immediately without sleeping so drop races with waiter registration.
            drop(held);
            let next = tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .expect("waiter must not hang on missed wakeup")
                .unwrap()
                .expect("second slot acquired");
            drop(next);
        }
    }
}
