// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{debug, info, warn};

pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(5 * 60);
const MAX_PACING_INTERVAL: Duration = Duration::from_secs(86_400);
const DEFAULT_TPM_WINDOW: Duration = Duration::from_secs(60);

/// The lowest rate adaptive pacing cuts to: one request a minute, which also
/// keeps its hold window at an hour or less. Without it, the 429s of a long
/// quota block would halve the rate again and again, and the pipeline would
/// crawl long after the quota had reset.
const ADAPTIVE_FLOOR_RPS: f64 = 1.0 / 60.0;
/// Above this rate adaptive pacing stops pacing: nothing is held back any more.
const ADAPTIVE_MAX_RPS: f64 = 1000.0;
/// How far back the send rate is measured when a 429 cuts it. Replies can take
/// many minutes, so a shorter window would mostly see the gaps between them.
const ADAPTIVE_RATE_WINDOW: Duration = Duration::from_secs(3600);
/// A hold lasts as long as this many sends take at the rate it tests, so every
/// rate is confirmed by a sample of about the same size.
const ADAPTIVE_HOLD_SENDS: f64 = 60.0;
/// The share of the rate that last drew a 429 the ramp returns to quickly.
const ADAPTIVE_SAFE_SHARE: f64 = 0.9;
/// The factor by which the ramp probes above that share, once per hold.
const ADAPTIVE_PROBE_STEP: f64 = 1.1;

#[derive(Default)]
struct RateLimitState {
    last_dispatch_at: Option<Instant>,
    token_window: VecDeque<(Instant, usize)>,
    window_tokens: usize,
}

impl RateLimitState {
    fn prune_expired(&mut self, now: Instant, window: Duration) {
        while let Some(&(_ts, tokens)) = self.token_window.front() {
            if now.saturating_duration_since(_ts) >= window {
                self.token_window.pop_front();
                self.window_tokens = self.window_tokens.saturating_sub(tokens);
            } else {
                break;
            }
        }
    }

    fn required_wait(
        &mut self,
        now: Instant,
        min_interval: Option<Duration>,
        max_tpm: Option<usize>,
        tpm_window: Duration,
    ) -> Option<Duration> {
        self.prune_expired(now, tpm_window);

        let rps_wait = min_interval
            .zip(self.last_dispatch_at)
            .and_then(|(interval, last)| last.checked_add(interval))
            .filter(|&until| until > now)
            .map(|until| until - now);

        let tpm_wait = max_tpm.and_then(|limit| {
            if self.window_tokens < limit {
                return None;
            }
            let mut remaining = self.window_tokens;
            for &(ts, tokens) in &self.token_window {
                remaining = remaining.saturating_sub(tokens);
                if remaining < limit {
                    let expires_at = ts + tpm_window;
                    return (expires_at > now).then(|| expires_at - now);
                }
            }
            None
        });

        match (rps_wait, tpm_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

/// A window in which the current rate is put to the test: every request sent
/// in it has to get its reply before the rate counts as confirmed.
struct Hold {
    id: u64,
    from: Instant,
    until: Instant,
    outstanding: usize,
}

/// The rate adaptive pacing sends at, learned from the provider's 429s.
///
/// It starts unpaced. Every new rate is held: it is confirmed once every
/// request sent in a window of `ADAPTIVE_HOLD_SENDS` sends has its reply, none
/// of them a 429. A confirmed rate is raised, doubling towards
/// `ADAPTIVE_SAFE_SHARE` of the rate that last failed and probing above it by
/// `ADAPTIVE_PROBE_STEP`, and the raised rate is held in turn.
///
/// A 429 on a raised rate means only that the step overshot, so pacing falls
/// back to the confirmed rate below it. A 429 on a confirmed rate, or before
/// any rate is confirmed, means the limit is lower than that, so pacing
/// halves the rate requests actually went out at.
///
/// Either way the provider's own window is exhausted for a while, and the
/// requests that run into it draw 429s that say nothing about the new rate.
/// So after a cut, pacing settles for one window of the new rate, ignoring
/// the 429s of requests sent in it, and only then holds the rate.
struct AdaptiveRate {
    started: Instant,
    sends: VecDeque<Instant>,
    rate: Option<f64>,
    confirmed: Option<f64>,
    ceiling: Option<f64>,
    settle_until: Option<Instant>,
    hold: Option<Hold>,
    next_hold_id: u64,
}

impl AdaptiveRate {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            sends: VecDeque::new(),
            rate: None,
            confirmed: None,
            ceiling: None,
            settle_until: None,
            hold: None,
            next_hold_id: 0,
        }
    }

    fn interval(&self) -> Option<Duration> {
        self.rate
            .and_then(|r| Duration::try_from_secs_f64(1.0 / r).ok())
    }

    /// Records a request going out, and returns the hold it counts towards.
    fn send(&mut self, now: Instant) -> Option<u64> {
        self.settle(now);
        self.prune(now);
        self.sends.push_back(now);
        let hold = self
            .hold
            .as_mut()
            .filter(|h| h.from <= now && now < h.until)?;
        hold.outstanding += 1;
        Some(hold.id)
    }

    /// Records the end of a request sent at `sent_at`: its reply, or its being
    /// dropped without one.
    fn reply(&mut self, sent_at: Instant, hold_id: Option<u64>, rate_limited: bool, now: Instant) {
        if let (Some(id), Some(hold)) = (hold_id, self.hold.as_mut())
            && hold.id == id
        {
            hold.outstanding = hold.outstanding.saturating_sub(1);
        }
        // A request sent before the last cut went out at the old rate, and one
        // sent while settling ran into the window the cut left exhausted, so
        // neither one's 429 says anything about the current rate.
        if rate_limited && self.settle_until.is_none_or(|until| sent_at >= until) {
            self.cut(now);
        }
        self.settle(now);
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&sent) = self.sends.front() {
            if now.saturating_duration_since(sent) >= ADAPTIVE_RATE_WINDOW {
                self.sends.pop_front();
            } else {
                break;
            }
        }
    }

    /// Requests per second over the last hour, or since start if that is
    /// shorter.
    fn measured_rate(&mut self, now: Instant) -> f64 {
        self.prune(now);
        let span = now
            .saturating_duration_since(self.started)
            .min(ADAPTIVE_RATE_WINDOW)
            .as_secs_f64()
            .max(1.0);
        self.sends.len() as f64 / span
    }

    fn cut(&mut self, now: Instant) {
        let (failed_at, rate, what) = match (self.rate, self.confirmed) {
            (Some(rate), Some(confirmed)) if rate > confirmed => (rate, confirmed, "back to"),
            _ => {
                let measured = self.measured_rate(now);
                let failed_at = self.rate.map_or(measured, |r| r.min(measured));
                self.confirmed = None;
                (
                    failed_at,
                    (failed_at / 2.0).max(ADAPTIVE_FLOOR_RPS),
                    "down to",
                )
            }
        };
        self.ceiling = Some(failed_at.max(ADAPTIVE_FLOOR_RPS));
        self.rate = Some(rate);
        let settle_until = now + Self::window(rate);
        self.settle_until = Some(settle_until);
        self.start_hold(settle_until);
        warn!("Adaptive pacing: 429 at {failed_at:.3} req/s, {what} {rate:.3} req/s");
    }

    /// How long `ADAPTIVE_HOLD_SENDS` sends take at `rate`.
    fn window(rate: f64) -> Duration {
        Duration::from_secs_f64(ADAPTIVE_HOLD_SENDS / rate)
    }

    fn start_hold(&mut self, from: Instant) {
        let Some(rate) = self.rate else {
            self.hold = None;
            return;
        };
        self.next_hold_id += 1;
        self.hold = Some(Hold {
            id: self.next_hold_id,
            from,
            until: from + Self::window(rate),
            outstanding: 0,
        });
    }

    /// Ends a hold that has passed: its window has closed and every request
    /// sent in it has its reply, none of them a 429 that cut the rate.
    fn settle(&mut self, now: Instant) {
        let passed = self
            .hold
            .as_ref()
            .is_some_and(|h| now >= h.until && h.outstanding == 0);
        if passed {
            self.hold = None;
            self.confirmed = self.rate;
            self.raise(now);
        }
    }

    fn raise(&mut self, now: Instant) {
        let (Some(rate), Some(ceiling)) = (self.rate, self.ceiling) else {
            return;
        };
        let safe = ADAPTIVE_SAFE_SHARE * ceiling;
        let raised = if rate < safe {
            (rate * 2.0).min(safe)
        } else {
            rate * ADAPTIVE_PROBE_STEP
        };
        if raised >= ADAPTIVE_MAX_RPS {
            self.rate = None;
            info!("Adaptive pacing: off");
            return;
        }
        self.rate = Some(raised);
        self.start_hold(now);
        info!("Adaptive pacing: {rate:.3} req/s held, up to {raised:.3} req/s");
    }
}

/// A request's claim on adaptive pacing, from its dispatch to its reply.
///
/// `finish` reports how the request ended. A ticket dropped without one, by a
/// cancelled review or an expired deadline, still counts the request off, or a
/// hold waiting for its reply would never end.
pub struct SendTicket {
    quota: Option<Arc<QuotaManager>>,
    sent_at: Instant,
    hold: Option<u64>,
}

impl SendTicket {
    pub fn finish<T>(mut self, result: &anyhow::Result<T>) {
        let rate_limited = matches!(
            result,
            Err(e) if matches!(
                crate::ai::classify_ai_error(e),
                crate::ai::AiErrorClass::RateLimit { .. }
            )
        );
        if let Some(quota) = self.quota.take() {
            quota.adaptive_reply(self.sent_at, self.hold, rate_limited);
        }
    }
}

impl Drop for SendTicket {
    fn drop(&mut self) {
        if let Some(quota) = self.quota.take() {
            quota.adaptive_reply(self.sent_at, self.hold, false);
        }
    }
}

pub struct QuotaManager {
    // Stores the time when we can resume making requests.
    // If None or in the past, we are free to go.
    blocked_until: Mutex<Option<Instant>>,
    // Serializes dispatch pacing so only one request waits and reserves the next slot.
    dispatch_gate: Mutex<()>,
    // Pacing interval derived from `max_rps` (1.0 / max_rps).
    min_interval: Option<Duration>,
    // Client-side tokens-per-minute ceiling across uncached input and output tokens.
    max_tpm: Option<usize>,
    // Sliding window duration for TPM tracking (default 60s).
    tpm_window: Duration,
    // Rate limit state protected by a synchronous mutex (never held across .await).
    rate_state: StdMutex<RateLimitState>,
    // The learned pacing rate, when `max_rps` is unset.
    adaptive: Option<StdMutex<AdaptiveRate>>,
}

impl Default for QuotaManager {
    fn default() -> Self {
        Self::new()
    }
}

impl QuotaManager {
    pub fn new() -> Self {
        Self::with_limits(None, None)
    }

    pub fn with_limits(max_rps: Option<f64>, max_tpm: Option<usize>) -> Self {
        Self::with_limits_and_window(max_rps, max_tpm, DEFAULT_TPM_WINDOW)
    }

    pub fn with_limits_and_window(
        max_rps: Option<f64>,
        max_tpm: Option<usize>,
        tpm_window: Duration,
    ) -> Self {
        let min_interval = match max_rps {
            Some(r) if r < 0.0 || !r.is_finite() => {
                warn!("Ignoring invalid max_rps value {r:?}; must be finite and non-negative");
                None
            }
            Some(0.0) => None,
            Some(r) => {
                Duration::try_from_secs_f64((1.0 / r).min(MAX_PACING_INTERVAL.as_secs_f64()))
                    .ok()
                    .filter(|d| !d.is_zero())
                    .map(|d| d.min(MAX_PACING_INTERVAL))
            }
            None => None,
        };
        Self {
            blocked_until: Mutex::new(None),
            dispatch_gate: Mutex::new(()),
            min_interval,
            max_tpm: max_tpm.filter(|&t| t > 0),
            tpm_window,
            rate_state: StdMutex::new(RateLimitState::default()),
            adaptive: None,
        }
    }

    /// The limiter a run configured with `settings` uses: a set `max_rps`
    /// paces at that rate, `0` not at all, and an unset one adapts the rate
    /// to the 429s the provider returns.
    pub fn from_settings(settings: &crate::settings::AiSettings) -> Self {
        let quota = Self::with_limits(settings.max_rps, settings.max_tpm);
        if settings.max_rps.is_some() {
            return quota;
        }
        quota.adaptively()
    }

    fn adaptively(mut self) -> Self {
        self.adaptive = Some(StdMutex::new(AdaptiveRate::new(Instant::now())));
        self
    }

    /// The interval between dispatches: the fixed one `max_rps` sets, or the
    /// one adaptive pacing has learned.
    fn pacing_interval(&self) -> Option<Duration> {
        self.min_interval.or_else(|| {
            let adaptive = self.adaptive.as_ref()?.lock().ok()?;
            adaptive.interval()
        })
    }

    /// Records a request going out to the provider. The ticket reports its
    /// end back to adaptive pacing, and does nothing without it.
    pub fn begin_send(self: &Arc<Self>) -> SendTicket {
        let now = Instant::now();
        let hold = self
            .adaptive
            .as_ref()
            .and_then(|a| a.lock().ok())
            .and_then(|mut a| a.send(now));
        SendTicket {
            quota: self.adaptive.is_some().then(|| self.clone()),
            sent_at: now,
            hold,
        }
    }

    fn adaptive_reply(&self, sent_at: Instant, hold: Option<u64>, rate_limited: bool) {
        if let Some(mut adaptive) = self.adaptive.as_ref().and_then(|a| a.lock().ok()) {
            adaptive.reply(sent_at, hold, rate_limited, Instant::now());
        }
    }

    pub fn record_tokens(&self, tokens: usize) {
        if self.max_tpm.is_none() || tokens == 0 {
            return;
        }
        if let Ok(mut state) = self.rate_state.lock() {
            let now = Instant::now();
            state.prune_expired(now, self.tpm_window);
            state.token_window.push_back((now, tokens));
            state.window_tokens = state.window_tokens.saturating_add(tokens);
        }
    }

    pub async fn is_in_cooldown(&self) -> bool {
        let guard = self.blocked_until.lock().await;
        if let Some(until) = *guard {
            until > Instant::now()
        } else {
            false
        }
    }

    pub async fn wait_for_cooldown(&self) -> Duration {
        let wait_start = Instant::now();
        let mut slept_any = false;

        loop {
            let quota_sleep = {
                let guard = self.blocked_until.lock().await;
                if let Some(until) = *guard {
                    let now = Instant::now();
                    if until > now { Some(until - now) } else { None }
                } else {
                    None
                }
            };

            if let Some(duration) = quota_sleep {
                debug!(
                    "{}Global AI rate limit/quota active. Waiting for {:.2}s...",
                    crate::ai::get_log_prefix(),
                    duration.as_secs_f64()
                );
                tokio::time::sleep(duration).await;
                slept_any = true;
                continue;
            }

            break;
        }

        if slept_any {
            crate::metrics::set_ai_quota_cooldown_secs(0);
            wait_start.elapsed()
        } else {
            Duration::ZERO
        }
    }

    pub async fn wait_for_pacing_checked<F>(&self, check: F) -> anyhow::Result<Option<Duration>>
    where
        F: Fn() -> anyhow::Result<()>,
    {
        if self.min_interval.is_none() && self.max_tpm.is_none() && self.adaptive.is_none() {
            check()?;
            return Ok(Some(Duration::ZERO));
        }

        let _gate = self.dispatch_gate.lock().await;
        check()?;

        if self.is_in_cooldown().await {
            return Ok(None);
        }

        let wait_start = Instant::now();
        let mut slept_any = false;

        loop {
            if self.is_in_cooldown().await {
                return Ok(None);
            }

            let interval = self.pacing_interval();
            let rate_wait = {
                let mut state = self.rate_state.lock().unwrap();
                state.required_wait(Instant::now(), interval, self.max_tpm, self.tpm_window)
            };

            if let Some(duration) = rate_wait {
                tracing::debug!(
                    "{}AI rate-limit pacing active. Waiting for {:.2}s...",
                    crate::ai::get_log_prefix(),
                    duration.as_secs_f64()
                );
                tokio::time::sleep(duration).await;
                slept_any = true;
                check()?;
                continue;
            }

            break;
        }

        {
            let mut state = self.rate_state.lock().unwrap();
            state.last_dispatch_at = Some(Instant::now());
        }

        let slept = if slept_any {
            Some(wait_start.elapsed())
        } else {
            Some(Duration::ZERO)
        };
        Ok(slept)
    }

    pub async fn wait_for_pacing(&self) -> Option<Duration> {
        self.wait_for_pacing_checked(|| Ok(()))
            .await
            .unwrap_or(None)
    }

    pub async fn wait_for_access(&self) -> Duration {
        let start = Instant::now();
        let mut slept_any = false;
        loop {
            let cooldown_slept = self.wait_for_cooldown().await;
            if !cooldown_slept.is_zero() {
                slept_any = true;
            }
            match self.wait_for_pacing().await {
                Some(pacing_slept) => {
                    if !pacing_slept.is_zero() {
                        slept_any = true;
                    }
                    break;
                }
                None => {
                    slept_any = true;
                    continue;
                }
            }
        }
        if slept_any {
            start.elapsed()
        } else {
            Duration::ZERO
        }
    }

    pub async fn report_success(&self) {
        let mut guard = self.blocked_until.lock().await;
        if guard.is_some() {
            *guard = None;
            crate::metrics::set_ai_quota_cooldown_secs(0);
            info!("AI request succeeded, resetting quota backoff.");
        }
    }

    /// Blocks all requests for `retry_after` and says why.
    ///
    /// `detail` is what the provider answered with, when it said more than the
    /// status code: it is the only way to tell an account-wide quota from a
    /// per-model one from a transient gateway limit in the log.
    pub async fn report_quota_error(&self, retry_after: Duration, detail: Option<&str>) {
        let retry_after = retry_after.min(MAX_RETRY_AFTER);
        let mut guard = self.blocked_until.lock().await;
        let resume_time = Instant::now() + retry_after;

        if let Some(current) = *guard {
            if resume_time > current {
                *guard = Some(resume_time);
            }
        } else {
            *guard = Some(resume_time);
        }
        let rem_secs = guard
            .and_then(|u| u.checked_duration_since(Instant::now()))
            .map_or(0, |d| d.as_secs());
        crate::metrics::set_ai_quota_cooldown_secs(rem_secs);

        match detail {
            Some(detail) => warn!(
                "Quota exhausted! Blocking all LLM requests for {:.2}s: {}",
                retry_after.as_secs_f64(),
                detail
            ),
            None => warn!(
                "Quota exhausted! Blocking all LLM requests for {:.2}s",
                retry_after.as_secs_f64()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quota_manager_zero_limits_disabled() {
        let quota = QuotaManager::with_limits(Some(0.0), Some(0));
        assert!(quota.min_interval.is_none());
        assert!(quota.max_tpm.is_none());
    }

    #[tokio::test]
    async fn test_max_rps_paces_requests() {
        let quota = QuotaManager::with_limits(Some(20.0), None);
        let t0 = Instant::now();

        let s1 = tokio::time::timeout(Duration::from_secs(5), quota.wait_for_access())
            .await
            .unwrap();
        assert_eq!(s1, Duration::ZERO);

        let _ = tokio::time::timeout(Duration::from_secs(5), quota.wait_for_access())
            .await
            .unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(45));
    }

    #[tokio::test]
    async fn test_max_rps_is_cancellation_safe() {
        let quota = std::sync::Arc::new(QuotaManager::with_limits(Some(2.0), None));
        let t0 = Instant::now();

        let s1 = tokio::time::timeout(Duration::from_secs(5), quota.wait_for_access())
            .await
            .unwrap();
        assert_eq!(s1, Duration::ZERO);

        let q2 = quota.clone();
        let _ = tokio::time::timeout(Duration::from_millis(50), async move {
            q2.wait_for_access().await;
        })
        .await;

        let _ = tokio::time::timeout(Duration::from_secs(5), quota.wait_for_access())
            .await
            .unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(450));
        assert!(t0.elapsed() < Duration::from_millis(850));
    }

    #[tokio::test]
    async fn test_max_rps_honours_concurrent_quota_error() {
        let quota = QuotaManager::with_limits(Some(25.0), None);

        let s1 = tokio::time::timeout(Duration::from_secs(5), quota.wait_for_access())
            .await
            .unwrap();
        assert_eq!(s1, Duration::ZERO);

        let t0 = Instant::now();
        quota
            .report_quota_error(Duration::from_millis(100), None)
            .await;

        let _ = tokio::time::timeout(Duration::from_secs(5), quota.wait_for_access())
            .await
            .unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(90));
    }

    #[tokio::test]
    async fn test_max_tpm_throttles_when_window_exceeded() {
        let quota =
            QuotaManager::with_limits_and_window(None, Some(1000), Duration::from_millis(150));
        let t_rec = Instant::now();
        quota.record_tokens(1000);

        let _ = tokio::time::timeout(Duration::from_secs(5), quota.wait_for_access())
            .await
            .unwrap();

        assert!(t_rec.elapsed() >= Duration::from_millis(140));
    }

    #[tokio::test]
    async fn test_max_tpm_sliding_window_multi_entry_expiry() {
        let quota =
            QuotaManager::with_limits_and_window(None, Some(1000), Duration::from_millis(150));

        let t0 = Instant::now();
        quota.record_tokens(600);
        tokio::time::sleep(Duration::from_millis(30)).await;
        quota.record_tokens(600);

        let _ = tokio::time::timeout(Duration::from_secs(5), quota.wait_for_access())
            .await
            .unwrap();

        assert!(t0.elapsed() >= Duration::from_millis(140));
    }

    #[tokio::test]
    async fn test_combined_max_rps_and_max_tpm() {
        let quota = QuotaManager::with_limits_and_window(
            Some(20.0),
            Some(1000),
            Duration::from_millis(150),
        );

        let s1 = quota.wait_for_access().await;
        assert_eq!(s1, Duration::ZERO);
        let t0 = Instant::now();
        quota.record_tokens(1000);

        let _ = tokio::time::timeout(Duration::from_secs(5), quota.wait_for_access())
            .await
            .unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(140));
    }

    fn secs(n: f64) -> Duration {
        Duration::from_secs_f64(n)
    }

    /// Sends one request a second for `n` seconds from `t0`, each replying
    /// half a second later without a 429.
    fn steady(a: &mut AdaptiveRate, t0: Instant, n: u32) {
        for i in 0..n {
            let sent = t0 + secs(i.into());
            let hold = a.send(sent);
            a.reply(sent, hold, false, sent + secs(0.5));
        }
    }

    #[tokio::test]
    async fn test_adaptive_pacing_is_unpaced_until_a_429() {
        let t0 = Instant::now();
        let mut a = AdaptiveRate::new(t0);
        steady(&mut a, t0, 100);
        assert_eq!(a.interval(), None);
    }

    #[tokio::test]
    async fn test_adaptive_pacing_halves_the_measured_rate_once_per_burst() {
        let t0 = Instant::now();
        let mut a = AdaptiveRate::new(t0);
        steady(&mut a, t0, 98);
        let first = a.send(t0 + secs(98.0));
        let second = a.send(t0 + secs(99.0));
        a.reply(t0 + secs(98.0), first, true, t0 + secs(100.0));
        // 100 sends over 100 seconds.
        assert_eq!(a.rate, Some(0.5));
        assert_eq!(a.ceiling, Some(1.0));
        assert_eq!(a.interval(), Some(secs(2.0)));

        // Sent before the cut, so it went out at the old rate.
        a.reply(t0 + secs(99.0), second, true, t0 + secs(100.5));
        assert_eq!(a.rate, Some(0.5));

        // Sent while settling, into the window the cut left exhausted.
        let settling = a.send(t0 + secs(150.0));
        assert_eq!(settling, None);
        a.reply(t0 + secs(150.0), settling, true, t0 + secs(151.0));
        assert_eq!(a.rate, Some(0.5));
    }

    #[tokio::test]
    async fn test_adaptive_pacing_holds_until_every_request_in_the_window_replies() {
        let t0 = Instant::now();
        let mut a = AdaptiveRate::new(t0);
        steady(&mut a, t0, 100);
        let cut_at = t0 + secs(100.0);
        a.reply(t0, None, true, cut_at);
        assert_eq!(a.rate, Some(0.5));
        // 60 sends at 0.5 req/s take 120 seconds: it settles for that long,
        // then holds for as long again.
        let hold_end = cut_at + secs(240.0);

        let slow = a.send(cut_at + secs(130.0));
        assert!(slow.is_some());
        let late = a.send(hold_end + secs(1.0));
        assert_eq!(late, None);
        a.reply(hold_end + secs(1.0), late, false, hold_end + secs(2.0));
        assert_eq!(a.rate, Some(0.5));

        // The slow reply, five minutes later, confirms the rate: it doubles,
        // but only to 90% of the rate that failed.
        let confirmed_at = cut_at + secs(430.0);
        a.reply(cut_at + secs(130.0), slow, false, confirmed_at);
        assert_eq!(a.confirmed, Some(0.5));
        assert_eq!(a.rate, Some(0.9));

        // That rate holds in turn, and passing it probes 10% above.
        let probe_at = confirmed_at + secs(60.0 / 0.9) + secs(1.0);
        let hold = a.send(probe_at);
        assert_eq!(a.confirmed, Some(0.9));
        assert!((a.rate.unwrap() - 0.99).abs() < 1e-9, "{:?}", a.rate);
        a.reply(probe_at, hold, false, probe_at + secs(1.0));
    }

    #[tokio::test]
    async fn test_adaptive_pacing_falls_back_on_a_step_and_halves_on_a_confirmed_rate() {
        let t0 = Instant::now();
        let mut a = AdaptiveRate::new(t0);
        a.rate = Some(0.99);
        a.confirmed = Some(0.9);
        a.ceiling = Some(1.0);

        // The step above the confirmed rate overshot: back to the confirmed
        // rate, not half of it.
        let mut now = t0 + secs(10.0);
        a.reply(now, None, true, now);
        assert_eq!(a.rate, Some(0.9));
        assert_eq!(a.ceiling, Some(0.99));

        // The confirmed rate itself fails once it has settled: the limit
        // dropped, so it halves.
        now = a.settle_until.unwrap() + secs(1.0);
        let hold = a.send(now);
        assert!(hold.is_some());
        a.reply(now, hold, true, now + secs(1.0));
        assert_eq!(a.confirmed, None);
        assert!(a.rate.unwrap() <= 0.45, "{:?}", a.rate);
    }

    #[tokio::test]
    async fn test_adaptive_pacing_never_cuts_below_the_floor() {
        let t0 = Instant::now();
        let mut a = AdaptiveRate::new(t0);
        let mut now = t0;
        for _ in 0..50 {
            now = a.settle_until.unwrap_or(now) + secs(1.0);
            let hold = a.send(now);
            a.reply(now, hold, true, now + secs(0.1));
        }
        assert_eq!(a.rate, Some(ADAPTIVE_FLOOR_RPS));
        assert_eq!(AdaptiveRate::window(ADAPTIVE_FLOOR_RPS), secs(3600.0));
    }

    #[tokio::test]
    async fn test_dropped_send_ticket_counts_off_its_hold() {
        let quota = Arc::new(QuotaManager::new().adaptively());
        let adaptive = || quota.adaptive.as_ref().unwrap().lock().unwrap();
        let failed = quota.begin_send();
        failed.finish::<()>(&Err(anyhow::Error::new(
            crate::ai::openai_common::OpenAiCompatError::RateLimitExceeded(Duration::ZERO),
        )));
        assert!(quota.pacing_interval().is_some());
        // Skip the settling, so the next send counts towards the hold.
        adaptive().hold.as_mut().unwrap().from = Instant::now();

        let ticket = quota.begin_send();
        assert_eq!(adaptive().hold.as_ref().unwrap().outstanding, 1);
        drop(ticket);
        assert_eq!(adaptive().hold.as_ref().unwrap().outstanding, 0);
    }

    #[test]
    fn test_fixed_and_disabled_limits_are_not_adaptive() {
        assert!(
            QuotaManager::with_limits(Some(2.0), None)
                .adaptive
                .is_none()
        );
        assert!(QuotaManager::with_limits(None, None).adaptive.is_none());
    }

    #[test]
    fn test_tiny_positive_max_rps_does_not_drop_pacing() {
        let quota = QuotaManager::with_limits(Some(1e-300), None);
        assert_eq!(quota.min_interval, Some(MAX_PACING_INTERVAL));
    }
}
