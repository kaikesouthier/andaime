//! The phases on one model: how each sends its requests, and which of them wait for the limiter.

use super::Bench;
use super::report::{RetryReport, millis, round3};
use super::sample::{Class, Sample, bench_request, measure};
use super::target::Target;
use andaime_core::ChatRequest;
use andaime_provider::{Lane, Provider, estimate_tokens_for};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// Requests the rate test keeps open at once. Past it the bench, not the provider, would be the
/// limit, so the row says the client was saturated.
const MAX_RATE_IN_FLIGHT: usize = 64;
/// Output tokens the rate test and the retry test ask for: they measure starts, not speed.
const SHORT_MAX_TOKENS: u32 = 32;
/// The most requests the retry test sends at once to provoke a 429.
const MAX_BURST: u32 = 32;
/// The longest `Retry-After` the retry test waits out.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(120);
/// How long after the `Retry-After` the second probe goes.
const RETRY_MARGIN: Duration = Duration::from_millis(100);

/// Streams open at once, and the most there were.
#[derive(Debug, Default)]
struct Gauge {
    now: AtomicU32,
    peak: AtomicU32,
}

struct InGauge<'a>(&'a Gauge);

impl Gauge {
    fn enter(&self) -> InGauge<'_> {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        InGauge(self)
    }
}

impl Drop for InGauge<'_> {
    fn drop(&mut self) {
        self.0.now.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Bench {
    /// One request through the account's limiter, as `LimitedProvider` makes an attempt: wait
    /// for a start and a permit, send, then tell the limiter how it went. `None` when the
    /// deadline or cancellation came first.
    async fn limited(
        &self,
        target: &Target,
        req: ChatRequest,
        origin: Instant,
        deadline: Option<Instant>,
        gauge: Option<&Gauge>,
    ) -> Option<Sample> {
        let est = estimate_tokens_for(&req, target.client.sends_reasoning());
        let until = async {
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let mut permit = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return None,
            () = until => return None,
            permit = target.limiter.acquire(Lane::Bulk, est) => permit,
        };
        let sample = {
            let _open = gauge.map(Gauge::enter);
            measure(target.client.as_ref(), req, &self.cancel, origin).await
        };
        if sample.class == Class::RateLimited {
            target.limiter.on_rate_limited(sample.retry_after);
        } else if sample.started_stream {
            target.limiter.on_success();
        }
        permit.record_tokens(sample.total_tokens);
        Some(sample)
    }

    pub(super) async fn speed(&self, target: &Target, model: &str) -> Vec<Sample> {
        let origin = Instant::now();
        let mut out = Vec::new();
        for _ in 0..self.settings.samples {
            if self.stopped() {
                break;
            }
            let Some(n) = self.budget.take() else { break };
            let req = bench_request(model, n, self.settings.max_tokens, 60);
            match self.limited(target, req, origin, None, None).await {
                Some(sample) => out.push(sample),
                None => break,
            }
        }
        out
    }

    /// Starts requests on a clock at `offered` a second for one step, on the bare client.
    /// Returns the samples and how often the bench's own in-flight cap made a start wait.
    pub(super) async fn rate_step(&self, target: &Arc<Target>, model: &str, offered: f64) -> (Vec<Sample>, u64) {
        let origin = Instant::now();
        let slots = Arc::new(Semaphore::new(MAX_RATE_IN_FLIGHT));
        let mut tasks = JoinSet::new();
        let mut saturated = 0;
        for i in 0u64.. {
            let Some(due) = Duration::try_from_secs_f64(i as f64 / offered).ok().filter(|d| *d < self.settings.step)
            else {
                break;
            };
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => break,
                () = tokio::time::sleep_until(origin + due) => {}
            }
            let Some(n) = self.budget.take() else { break };
            let slot = if let Ok(slot) = Arc::clone(&slots).try_acquire_owned() {
                slot
            } else {
                saturated += 1;
                let Ok(slot) = Arc::clone(&slots).acquire_owned().await else { break };
                slot
            };
            let target = Arc::clone(target);
            let cancel = self.cancel.clone();
            let req = bench_request(model, n, SHORT_MAX_TOKENS, 5);
            tasks.spawn(async move {
                let _slot = slot;
                measure(target.client.as_ref(), req, &cancel, origin).await
            });
        }
        (join(tasks).await, saturated)
    }

    /// `level` workers that each send back to back for one step, through the limiter.
    pub(super) async fn concurrency_step(
        self: &Arc<Self>,
        target: &Arc<Target>,
        model: &str,
        level: u32,
    ) -> (Vec<Sample>, u32) {
        let origin = Instant::now();
        let deadline = origin + self.settings.step;
        let gauge = Arc::new(Gauge::default());
        let mut workers = JoinSet::new();
        for _ in 0..level {
            let (bench, target, gauge, model) =
                (Arc::clone(self), Arc::clone(target), Arc::clone(&gauge), model.to_owned());
            workers.spawn(async move {
                let mut out = Vec::new();
                while Instant::now() < deadline && !bench.stopped() {
                    let Some(n) = bench.budget.take() else { break };
                    let req = bench_request(&model, n, bench.settings.max_tokens, 60);
                    let Some(sample) = bench.limited(&target, req, origin, Some(deadline), Some(&gauge)).await else {
                        bench.budget.give_back();
                        break;
                    };
                    out.push(sample);
                }
                out
            });
        }
        let samples = join(workers).await.into_iter().flatten().collect();
        (samples, gauge.peak.load(Ordering::SeqCst))
    }

    /// A burst to provoke a 429, then a request at half its `Retry-After` and one after it.
    pub(super) async fn retry(&self, target: &Arc<Target>, model: &str) -> (RetryReport, Vec<Sample>) {
        let max_rps = target.limiter.limits().max_rps;
        let mut burst = 4;
        while f64::from(burst) < max_rps * 3.0 + 2.0 && burst < MAX_BURST {
            burst += 1;
        }
        let origin = Instant::now();
        let mut tasks = JoinSet::new();
        for _ in 0..burst {
            let Some(n) = self.budget.take() else { break };
            let (target, cancel) = (Arc::clone(target), self.cancel.clone());
            let req = bench_request(model, n, SHORT_MAX_TOKENS, 5);
            tasks.spawn(async move { measure(target.client.as_ref(), req, &cancel, origin).await });
        }
        let mut samples = join(tasks).await;
        samples.sort_by_key(|s| s.ended);
        let limited: Vec<&Sample> = samples.iter().filter(|s| s.class == Class::RateLimited).collect();
        let mut report = RetryReport {
            burst,
            rate_limited: limited.len(),
            without_retry_after: limited.iter().filter(|s| s.retry_after.is_none()).count(),
            ..RetryReport::default()
        };
        let Some(first) = limited.first() else {
            report.note = Some(format!("no 429 in a burst of {burst}"));
            return (report, samples);
        };
        let Some(wait) = first.retry_after else {
            report.note = Some("the 429s came without Retry-After".to_owned());
            return (report, samples);
        };
        report.retry_after_ms = Some(round3(millis(wait)));
        if wait > MAX_RETRY_WAIT {
            report.note = Some("Retry-After is over two minutes: not waited out".to_owned());
            return (report, samples);
        }
        let refused_at = first.ended;
        let mut probes = Vec::new();
        for at in [refused_at + wait / 2, refused_at + wait + RETRY_MARGIN] {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => break,
                () = tokio::time::sleep_until(at) => {}
            }
            let Some(n) = self.budget.take() else { break };
            let req = bench_request(model, n, SHORT_MAX_TOKENS, 5);
            probes.push(measure(target.client.as_ref(), req, &self.cancel, origin).await);
        }
        report.early = probes.first().map(|s| s.class);
        report.honored = probes.get(1).map(|s| s.class);
        samples.extend(probes);
        (report, samples)
    }
}

async fn join<T: 'static>(mut tasks: JoinSet<T>) -> Vec<T> {
    let mut out = Vec::new();
    while let Some(done) = tasks.join_next().await {
        match done {
            Ok(value) => out.push(value),
            Err(e) => tracing::warn!(error = %e, "a bench task failed"),
        }
    }
    out
}
