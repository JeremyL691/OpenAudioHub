use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use reqwest::{Request, RequestBuilder, StatusCode, header};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::{AiError, upstream_error};

#[derive(Default)]
struct Metrics {
    requests: u64,
    audio_requests: u64,
    audio_ms: u64,
    rate_limited: u64,
    retry_requests: u64,
    queue_ms: u64,
}

impl Metrics {
    fn admitted(&mut self, audio: bool, retry: bool, queue_ms: u64) {
        self.requests += 1;
        self.audio_requests += u64::from(audio);
        self.retry_requests += u64::from(retry);
        self.queue_ms += queue_ms;
    }

    fn requests_per_audio_hour(&self) -> Option<f64> {
        (self.audio_ms > 0).then(|| self.audio_requests as f64 * 3_600_000.0 / self.audio_ms as f64)
    }

    fn retry_multiplier(&self) -> Option<f64> {
        let first = self.requests - self.retry_requests;
        (first > 0).then(|| self.requests as f64 / first as f64)
    }
}

fn metrics() -> &'static Mutex<Metrics> {
    static METRICS: OnceLock<Mutex<Metrics>> = OnceLock::new();
    METRICS.get_or_init(Mutex::default)
}

tokio::task_local! {
    static AUDIO: ();
    static RETRY: ();
}

pub(crate) fn record_audio_ms(duration: i64) {
    metrics().lock().unwrap().audio_ms += duration.max(0) as u64;
}

pub(crate) async fn audio_attempt<T>(retry: bool, send: impl Future<Output = T>) -> T {
    if retry {
        AUDIO.scope((), RETRY.scope((), send)).await
    } else {
        AUDIO.scope((), send).await
    }
}

pub(crate) async fn log_metrics() {
    let mut ticks = tokio::time::interval(Duration::from_secs(60));
    ticks.tick().await;
    loop {
        ticks.tick().await;
        let m = metrics().lock().unwrap();
        if m.requests == 0 {
            continue;
        }
        tracing::info!(
            requests = m.requests,
            audio_requests = m.audio_requests,
            audio_ms = m.audio_ms,
            requests_per_audio_hour = ?m.requests_per_audio_hour(),
            rate_limited = m.rate_limited,
            retry_requests = m.retry_requests,
            retry_multiplier = ?m.retry_multiplier(),
            queue_ms = m.queue_ms,
            mean_queue_ms = m.queue_ms as f64 / m.requests as f64,
            "AI upstream process totals"
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Priority {
    Background,
    Interactive,
}

#[derive(Clone, Copy)]
struct Limits {
    concurrency: u64,
    rpm: u64,
    tpm: u64,
}

fn limits() -> Limits {
    let read =
        |name, default| crate::config::number(name, default, 1, 10_000_000).unwrap_or(default);
    Limits {
        concurrency: read("AI_UPSTREAM_CONCURRENCY", 4),
        rpm: read("AI_UPSTREAM_RPM", 60),
        tpm: read("AI_UPSTREAM_TPM", 240_000),
    }
}

#[derive(PartialEq, Eq, Hash)]
struct Scope {
    origin: String,
    credential: [u8; 32],
}

struct State {
    active: u64,
    requests: f64,
    tokens: f64,
    updated: Instant,
    cooldown: Instant,
    failures: u32,
    waiting: [u64; 2],
    interactive_streak: u8,
}

struct Pool {
    limits: Limits,
    state: Mutex<State>,
    changed: Notify,
}

impl Pool {
    fn new(limits: Limits) -> Self {
        let now = Instant::now();
        Self {
            limits,
            state: Mutex::new(State {
                active: 0,
                requests: limits.rpm.min(limits.concurrency) as f64,
                tokens: limits.tpm as f64,
                updated: now,
                cooldown: now,
                failures: 0,
                waiting: [0, 0],
                interactive_streak: 0,
            }),
            changed: Notify::new(),
        }
    }

    async fn enter(self: &Arc<Self>, tokens: u64, priority: Priority) -> Arc<Permit> {
        let i = usize::from(priority == Priority::Interactive);
        self.state.lock().unwrap().waiting[i] += 1;
        let _waiter = Waiter(self, i);
        let tokens = tokens.min(self.limits.tpm) as f64;
        let queued = Instant::now();
        loop {
            let delay = {
                let mut state = self.state.lock().unwrap();
                let now = Instant::now();
                let elapsed = now.duration_since(state.updated).as_secs_f64();
                state.updated = now;
                state.requests = (state.requests + elapsed * self.limits.rpm as f64 / 60.0)
                    .min(self.limits.rpm.min(self.limits.concurrency) as f64);
                state.tokens = (state.tokens + elapsed * self.limits.tpm as f64 / 60.0)
                    .min(self.limits.tpm as f64);
                let preferred = usize::from(
                    state.waiting[1] > 0 && (state.waiting[0] == 0 || state.interactive_streak < 3),
                );
                if state.active < self.limits.concurrency
                    && i == preferred
                    && now >= state.cooldown
                    && state.requests >= 1.0
                    && state.tokens >= tokens
                {
                    state.active += 1;
                    state.requests -= 1.0;
                    state.tokens -= tokens;
                    state.interactive_streak = if i == 1 {
                        state.interactive_streak.saturating_add(1)
                    } else {
                        0
                    };
                    tracing::debug!(
                        queue_ms = queued.elapsed().as_millis() as u64,
                        "AI upstream admitted"
                    );
                    return Arc::new(Permit(self.clone()));
                }
                state
                    .cooldown
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(100))
            };
            tokio::select! {
                _ = self.changed.notified() => {},
                _ = tokio::time::sleep(delay) => {},
            }
        }
    }

    fn observe(&self, response: &reqwest::Response) {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            let delay = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|header| header.to_str().ok())
                .and_then(|value| retry_after(value, SystemTime::now()))
                .unwrap_or(Duration::from_secs(2));
            state.cooldown = state.cooldown.max(now + delay);
            tracing::debug!(
                cooldown_ms = delay.as_millis() as u64,
                "AI upstream rate limited"
            );
        }
        if response.status().is_server_error() {
            state.failures += 1;
            if state.failures >= 5 {
                state.failures = 0;
                state.cooldown = state.cooldown.max(now + Duration::from_secs(15));
            }
        } else {
            state.failures = 0;
        }
    }
}

struct Waiter<'a>(&'a Pool, usize);

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().waiting[self.1] -= 1;
        self.0.changed.notify_waiters();
    }
}

struct Permit(Arc<Pool>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().active -= 1;
        self.0.changed.notify_waiters();
    }
}

pub(crate) struct Response {
    response: reqwest::Response,
    _permit: Arc<Permit>,
}

impl Response {
    pub(crate) fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub(crate) fn headers(&self) -> &header::HeaderMap {
        self.response.headers()
    }

    pub(crate) fn content_length(&self) -> Option<u64> {
        self.response.content_length()
    }

    pub(crate) async fn json<T: serde::de::DeserializeOwned>(self) -> reqwest::Result<T> {
        let Self { response, _permit } = self;
        response.json().await
    }

    pub(crate) async fn bytes(self) -> reqwest::Result<axum::body::Bytes> {
        let Self { response, _permit } = self;
        response.bytes().await
    }

    pub(crate) async fn chunk(&mut self) -> reqwest::Result<Option<axum::body::Bytes>> {
        self.response.chunk().await
    }
}

type Pools = HashMap<Scope, (Arc<Pool>, Instant)>;

fn pool(request: &Request) -> Arc<Pool> {
    static POOLS: OnceLock<Mutex<Pools>> = OnceLock::new();
    let mut digest = Sha256::new();
    for name in [
        header::AUTHORIZATION.as_str(),
        "x-goog-api-key",
        "xi-api-key",
    ] {
        if let Some(value) = request.headers().get(name) {
            digest.update(value.as_bytes());
        }
    }
    let key = Scope {
        origin: request.url().origin().ascii_serialization(),
        credential: digest.finalize().into(),
    };
    let mut pools = POOLS.get_or_init(Mutex::default).lock().unwrap();
    pools.retain(|_, (pool, last)| {
        Arc::strong_count(pool) > 1 || last.elapsed() < Duration::from_secs(3600)
    });
    let (pool, last) = pools
        .entry(key)
        .or_insert_with(|| (Arc::new(Pool::new(limits())), Instant::now()));
    *last = Instant::now();
    pool.clone()
}

fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    let delay = if let Ok(seconds) = value.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        let date =
            time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc2822)
                .ok()?;
        SystemTime::from(date)
            .duration_since(now)
            .unwrap_or_default()
    };
    Some(delay.min(Duration::from_secs(3600)))
}

pub(crate) async fn send(
    builder: RequestBuilder,
    priority: Priority,
    tokens: u64,
) -> Result<Response, AiError> {
    send_raw(builder, priority, tokens)
        .await
        .map_err(upstream_error)
}

pub(crate) async fn send_raw(
    builder: RequestBuilder,
    priority: Priority,
    tokens: u64,
) -> reqwest::Result<Response> {
    let (client, request) = builder.build_split();
    execute_raw(&client, request?, priority, tokens).await
}

pub(crate) async fn send_retrying(
    builder: RequestBuilder,
    tokens: u64,
) -> Result<Response, AiError> {
    let mut retried = false;
    for attempt in 1..ATTEMPTS {
        let Some(request) = builder.try_clone() else {
            break;
        };
        let response = if attempt == 1 {
            send(request, Priority::Background, tokens).await
        } else {
            RETRY
                .scope((), send(request, Priority::Background, tokens))
                .await
        };
        let transient = match &response {
            Ok(response) => {
                response.status() == StatusCode::TOO_MANY_REQUESTS
                    || response.status().is_server_error()
            }
            Err(error) => error.retryable,
        };
        if !transient {
            return response;
        }
        drop(response);
        retried = true;
        tracing::debug!(attempt, "Retrying AI upstream");
        tokio::time::sleep(retry_delay(attempt)).await;
    }
    if retried {
        RETRY
            .scope((), send(builder, Priority::Background, tokens))
            .await
    } else {
        send(builder, Priority::Background, tokens).await
    }
}

pub(crate) async fn execute(
    client: &reqwest::Client,
    request: Request,
    priority: Priority,
    tokens: u64,
) -> Result<Response, AiError> {
    execute_raw(client, request, priority, tokens)
        .await
        .map_err(upstream_error)
}

async fn execute_raw(
    client: &reqwest::Client,
    request: Request,
    priority: Priority,
    tokens: u64,
) -> reqwest::Result<Response> {
    let pool = pool(&request);
    let queued = Instant::now();
    let permit = pool.enter(tokens, priority).await;
    metrics().lock().unwrap().admitted(
        AUDIO.try_with(|_| ()).is_ok(),
        RETRY.try_with(|_| ()).is_ok(),
        queued.elapsed().as_millis() as u64,
    );
    let response = client.execute(request).await?;
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        metrics().lock().unwrap().rate_limited += 1;
    }
    pool.observe(&response);
    tracing::debug!(status = response.status().as_u16(), "AI upstream response");
    Ok(Response {
        response,
        _permit: permit,
    })
}

pub(crate) fn background_tokens(body: &serde_json::Value, output: u32) -> u64 {
    let bytes = serde_json::to_vec(body).map_or(0, |body| body.len() as u64);
    bytes.div_ceil(3) + u64::from(output)
}

pub(crate) const ATTEMPTS: u32 = 3;

pub(crate) fn retry_delay(attempt: u32) -> Duration {
    let delay = (2.0 * 2f64.powi(attempt as i32 - 1)).min(120.0);
    let jitter = rand::random_range(0.0..=(0.2 * delay).min(1.0));
    Duration::from_secs_f64(delay + jitter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_metrics_distinguish_retries_and_audio() {
        let mut m = Metrics {
            audio_ms: 1_800_000,
            ..Metrics::default()
        };
        m.admitted(true, false, 100);
        m.admitted(true, true, 40);
        m.admitted(false, false, 10);
        assert_eq!(m.requests_per_audio_hour(), Some(4.0));
        assert_eq!(m.retry_multiplier(), Some(1.5));
        assert_eq!(m.queue_ms, 150);
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        assert_eq!(
            retry_after("12", SystemTime::UNIX_EPOCH),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            retry_after("Thu, 01 Jan 1970 00:00:05 GMT", SystemTime::UNIX_EPOCH),
            Some(Duration::from_secs(5))
        );
        assert_eq!(retry_after("garbage", SystemTime::UNIX_EPOCH), None);
    }

    #[tokio::test]
    async fn queued_requests_wait_for_capacity_and_interactive_goes_first() {
        let pool = Arc::new(Pool::new(Limits {
            concurrency: 1,
            rpm: 600_000,
            tpm: 1000,
        }));
        let first = pool.enter(0, Priority::Background).await;
        let background = pool.enter(0, Priority::Background);
        let interactive = pool.enter(0, Priority::Interactive);
        tokio::pin!(background, interactive);
        assert!(futures_util::poll!(&mut background).is_pending());
        assert!(futures_util::poll!(&mut interactive).is_pending());
        drop(first);
        let next = tokio::select! {
            _ = &mut background => panic!("background bypassed interactive work"),
            permit = &mut interactive => permit,
        };
        assert!(futures_util::poll!(&mut background).is_pending());
        drop(next);
        drop(background.await);
    }
}
