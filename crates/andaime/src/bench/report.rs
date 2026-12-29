//! The report: what every step measured, counted and spread, and the JSON file it goes to.

use super::args::Settings;
use super::sample::{Class, Sample};
use andaime_provider::LimiterSnapshot;
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// A step whose share of failures stays under this counts as clean.
pub(super) const CLEAN_SHARE: f64 = 0.02;

/// Spread over a set of values.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(crate) struct Dist {
    pub(crate) n: usize,
    pub(crate) p50: f64,
    pub(crate) p95: f64,
    pub(crate) max: f64,
}

pub(super) fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

pub(super) fn dist(values: impl IntoIterator<Item = f64>) -> Option<Dist> {
    let mut values: Vec<f64> = values.into_iter().filter(|v| v.is_finite()).collect();
    values.sort_by(f64::total_cmp);
    let last = values.len().checked_sub(1)?;
    let at = |pct: usize| values.get(last * pct / 100).copied().map_or(0.0, round3);
    Some(Dist { n: values.len(), p50: at(50), p95: at(95), max: at(100) })
}

pub(super) fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

pub(super) fn count_classes<'a>(samples: impl IntoIterator<Item = &'a Sample>) -> BTreeMap<Class, u64> {
    let mut out = BTreeMap::new();
    for s in samples {
        *out.entry(s.class).or_insert(0) += 1;
    }
    out
}

fn share(part: usize, whole: usize) -> f64 {
    if whole == 0 { 0.0 } else { round3(part as f64 / whole as f64) }
}

/// The speed test.
#[derive(Debug, Serialize)]
pub(crate) struct SpeedReport {
    pub(crate) samples: usize,
    pub(crate) replies: BTreeMap<Class, u64>,
    pub(crate) ttft_ms: Option<Dist>,
    pub(crate) tokens_per_sec: Option<Dist>,
    pub(crate) latency_ms: Option<Dist>,
}

/// Starts and 429s in one second of a rate step.
#[derive(Debug, Serialize)]
pub(crate) struct Second {
    pub(crate) second: u64,
    pub(crate) started: usize,
    pub(crate) rate_limited: usize,
}

/// One offered rate.
#[derive(Debug, Serialize)]
pub(crate) struct RateRow {
    pub(crate) offered_rps: f64,
    pub(crate) started: usize,
    pub(crate) rate_limited: usize,
    /// Starts not refused with a 429, per second of the step.
    pub(crate) accepted_rps: f64,
    pub(crate) limited_share: f64,
    pub(crate) replies: BTreeMap<Class, u64>,
    pub(crate) ttft_ms: Option<Dist>,
    pub(crate) retry_after_ms: Option<Dist>,
    /// Starts that had to wait for the bench's own in-flight cap.
    pub(crate) client_saturated: u64,
    pub(crate) by_second: Vec<Second>,
}

/// One concurrency level.
#[derive(Debug, Serialize)]
pub(crate) struct ConcurrencyRow {
    pub(crate) level: u32,
    pub(crate) requests: usize,
    /// The most requests that were open at once.
    pub(crate) peak_in_flight: u32,
    /// Requests the provider failed (429, model limit, refused, failed, dropped).
    pub(crate) failed_share: f64,
    pub(crate) replies: BTreeMap<Class, u64>,
    pub(crate) ttft_ms: Option<Dist>,
    pub(crate) tokens_per_sec: Option<Dist>,
    /// Output tokens of every stream together, per second of the step.
    pub(crate) output_tokens_per_sec: f64,
    pub(crate) latency_ms: Option<Dist>,
}

/// The retry test.
#[derive(Debug, Default, Serialize)]
pub(crate) struct RetryReport {
    pub(crate) burst: u32,
    pub(crate) rate_limited: usize,
    /// 429s that came without a `Retry-After`.
    pub(crate) without_retry_after: usize,
    /// The first 429's `Retry-After`.
    pub(crate) retry_after_ms: Option<f64>,
    /// A request sent at half the `Retry-After`.
    pub(crate) early: Option<Class>,
    /// A request sent just after it.
    pub(crate) honored: Option<Class>,
    pub(crate) note: Option<String>,
}

/// Everything measured on one model.
#[derive(Debug, Serialize)]
pub(crate) struct ModelReport {
    pub(crate) model: String,
    pub(crate) requests: usize,
    /// Every answer of every phase.
    pub(crate) replies: BTreeMap<Class, u64>,
    pub(crate) ttft_ms: Option<Dist>,
    pub(crate) tokens_per_sec: Option<Dist>,
    pub(crate) speed: Option<SpeedReport>,
    pub(crate) rate: Vec<RateRow>,
    /// The highest offered rate with almost no 429s.
    pub(crate) sustained_rps: Option<f64>,
    pub(crate) max_accepted_rps: Option<f64>,
    pub(crate) concurrency: Vec<ConcurrencyRow>,
    /// The highest level with almost no failures.
    pub(crate) max_clean_concurrency: Option<u32>,
    pub(crate) retry: Option<RetryReport>,
    /// The first error message of each kind (scrubbed by the client).
    pub(crate) error_samples: BTreeMap<Class, String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ProviderReport {
    pub(crate) provider: String,
    pub(crate) account: String,
    pub(crate) host: String,
    pub(crate) models: Vec<ModelReport>,
    /// The account's limiter at the end: its rate now, its 429s and its last cut.
    pub(crate) limiter: LimiterSnapshot,
}

#[derive(Debug, Serialize)]
pub(crate) struct Report {
    pub(crate) version: u32,
    pub(crate) started_at_unix: u64,
    pub(crate) seconds: f64,
    pub(crate) requests: u64,
    /// Why the run ended before its plan did, if it did.
    pub(crate) stopped_early: Option<String>,
    pub(crate) settings: Settings,
    pub(crate) providers: Vec<ProviderReport>,
}

pub(super) fn rate_row(offered: f64, samples: &[Sample], saturated: u64, step: Duration) -> RateRow {
    let limited = samples.iter().filter(|s| s.class == Class::RateLimited).count();
    let mut by_second: BTreeMap<u64, (usize, usize)> = BTreeMap::new();
    for s in samples {
        let entry = by_second.entry(s.at.as_secs()).or_default();
        entry.0 += 1;
        entry.1 += usize::from(s.class == Class::RateLimited);
    }
    RateRow {
        offered_rps: offered,
        started: samples.len(),
        rate_limited: limited,
        accepted_rps: round3((samples.len() - limited) as f64 / step.as_secs_f64()),
        limited_share: share(limited, samples.len()),
        replies: count_classes(samples),
        ttft_ms: dist(samples.iter().filter_map(|s| s.ttft).map(millis)),
        retry_after_ms: dist(samples.iter().filter_map(|s| s.retry_after).map(millis)),
        client_saturated: saturated,
        by_second: by_second
            .into_iter()
            .map(|(second, (started, rate_limited))| Second { second, started, rate_limited })
            .collect(),
    }
}

pub(super) fn concurrency_row(level: u32, samples: &[Sample], peak: u32, step: Duration) -> ConcurrencyRow {
    let failed = samples.iter().filter(|s| s.class.is_failure()).count();
    let output: u64 = samples.iter().filter(|s| s.started_stream).map(|s| s.output_tokens).sum();
    ConcurrencyRow {
        level,
        requests: samples.len(),
        peak_in_flight: peak,
        failed_share: share(failed, samples.len()),
        replies: count_classes(samples),
        ttft_ms: dist(samples.iter().filter_map(|s| s.ttft).map(millis)),
        tokens_per_sec: dist(samples.iter().filter_map(|s| s.tokens_per_sec)),
        output_tokens_per_sec: round3(output as f64 / step.as_secs_f64()),
        latency_ms: dist(samples.iter().filter(|s| s.started_stream).map(|s| millis(s.latency))),
    }
}

pub(super) fn write_report(path: &Path, report: &Report) -> Result<()> {
    let json = serde_json::to_vec_pretty(report).context("encoding the report")?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}
