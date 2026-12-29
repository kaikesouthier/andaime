//! `andaime bench`: measures the model providers in `andaime.toml` before Andaime relies on
//! them. A port of the `provider-bench` prototype onto Andaime's own client and limiter.
//!
//! For each provider and model it runs these phases:
//!
//! - **speed**: requests one after another, through the account's limiter: time to first
//!   token and tokens per second.
//! - **rate**: requests that start on a clock at each offered rate (open loop), on the bare
//!   client with no limiter: the start rate the account takes before it answers 429.
//! - **concurrency**: a ramp of workers that each send back to back (closed loop), through the
//!   limiter so that starts stay within the configured rate: how many streams the provider
//!   lets run at once.
//! - **retry**: a burst to provoke a 429, then one request at half its `Retry-After` and one
//!   just after it: what the server asks for, and whether waiting it out works.
//!
//! Every answer is classified as an agent would classify it (good, lazy, empty, dropped,
//! filtered, cut off, refused) and counted per model. A paid provider bills every request, so
//! `--max-requests` caps the run. Keys never reach the output: the client scrubs the server's
//! text, and the report names an endpoint by its host only.

mod args;
mod report;
mod sample;
mod steps;
mod summary;
mod target;

pub(crate) use self::args::BenchArgs;
use self::args::{Phase, Settings};
use self::report::{
    CLEAN_SHARE, ModelReport, ProviderReport, Report, SpeedReport, concurrency_row, count_classes, dist, millis,
    rate_row, round3, write_report,
};
use self::sample::Sample;
use self::summary::summary;
use self::target::{Target, targets};
use andaime_controller::config::Env;
use anyhow::Result;
use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// What the run may still spend, and the request counter for unique prompts.
#[derive(Debug)]
struct Budget {
    left: AtomicU64,
    sent: AtomicU64,
}

impl Budget {
    /// Takes one request from the budget; `None` once it is spent.
    fn take(&self) -> Option<u64> {
        // A compare-and-swap loop: `fetch_update` is deprecated from Rust 1.99 (as `try_update`,
        // which the minimum supported 1.89 lacks).
        let mut left = self.left.load(Ordering::SeqCst);
        loop {
            let less = left.checked_sub(1)?;
            match self.left.compare_exchange_weak(left, less, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(now) => left = now,
            }
        }
        Some(self.sent.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// Returns a request that was taken but never sent.
    fn give_back(&self) {
        self.left.fetch_add(1, Ordering::SeqCst);
        self.sent.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The run's shared state.
struct Bench {
    settings: Settings,
    budget: Budget,
    cancel: CancellationToken,
    /// A step has run: the next one waits for the pause first.
    busy: AtomicBool,
}

/// Runs every phase on every model of every target.
pub(crate) async fn bench(targets: Vec<Target>, settings: Settings, cancel: CancellationToken) -> Report {
    let started_at_unix = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let wall = Instant::now();
    let bench = Arc::new(Bench {
        budget: Budget { left: AtomicU64::new(settings.max_requests), sent: AtomicU64::new(0) },
        settings,
        cancel,
        busy: AtomicBool::new(false),
    });
    let mut providers = Vec::new();
    for target in targets {
        let target = Arc::new(target);
        let mut models = Vec::new();
        for model in &target.models {
            models.push(bench.model(&target, model).await);
        }
        providers.push(ProviderReport {
            provider: target.provider.clone(),
            account: target.account.clone(),
            host: target.host.clone(),
            models,
            limiter: target.limiter.snapshot(),
        });
    }
    let requests = bench.budget.sent.load(Ordering::SeqCst);
    let stopped_early = if bench.cancel.is_cancelled() {
        Some("interrupted".to_owned())
    } else if bench.budget.left.load(Ordering::SeqCst) == 0 {
        Some(format!("the budget of {} requests ran out", bench.settings.max_requests))
    } else {
        None
    };
    Report {
        version: 1,
        started_at_unix,
        seconds: round3(wall.elapsed().as_secs_f64()),
        requests,
        stopped_early,
        settings: bench.settings.clone(),
        providers,
    }
}

impl Bench {
    fn stopped(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn runs(&self, phase: Phase) -> bool {
        self.settings.phases.contains(&phase) && !self.stopped()
    }

    /// Waits out the pause before a step (not before the run's first): a provider's start
    /// bucket refills and its concurrency drains, so one step's load does not skew the next.
    /// False when the run was stopped.
    async fn settle(&self) -> bool {
        if self.busy.swap(true, Ordering::SeqCst) && !self.settings.pause.is_zero() {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => {}
                () = tokio::time::sleep(self.settings.pause) => {}
            }
        }
        !self.stopped()
    }

    async fn model(self: &Arc<Self>, target: &Arc<Target>, model: &str) -> ModelReport {
        let mut all: Vec<Sample> = Vec::new();
        let speed = if self.runs(Phase::Speed) && self.settle().await {
            let samples = self.speed(target, model).await;
            tracing::info!(provider = %target.provider, model, samples = samples.len(), "speed measured");
            let report = SpeedReport {
                samples: samples.len(),
                replies: count_classes(&samples),
                ttft_ms: dist(samples.iter().filter_map(|s| s.ttft).map(millis)),
                tokens_per_sec: dist(samples.iter().filter_map(|s| s.tokens_per_sec)),
                latency_ms: dist(samples.iter().filter(|s| s.started_stream).map(|s| millis(s.latency))),
            };
            all.extend(samples);
            Some(report)
        } else {
            None
        };

        let mut rate = Vec::new();
        if self.runs(Phase::Rate) {
            for &offered in &self.settings.rates {
                if !self.settle().await {
                    break;
                }
                let samples = self.rate_step(target, model, offered).await;
                let row = rate_row(offered, &samples.0, samples.1, self.settings.step);
                tracing::info!(provider = %target.provider, model, offered, started = row.started, rate_limited = row.rate_limited, "rate step");
                all.extend(samples.0);
                let stop = row.started > 0 && row.limited_share >= self.settings.stop_error_rate;
                rate.push(row);
                if stop {
                    break;
                }
            }
        }
        let clean_rates = rate.iter().filter(|r| r.started > 0 && r.limited_share < CLEAN_SHARE);
        let sustained_rps = clean_rates.map(|r| r.offered_rps).reduce(f64::max);
        let max_accepted_rps = rate.iter().map(|r| r.accepted_rps).reduce(f64::max);

        let mut concurrency = Vec::new();
        if self.runs(Phase::Concurrency) {
            for &level in &self.settings.ramp {
                if !self.settle().await {
                    break;
                }
                let (samples, peak) = self.concurrency_step(target, model, level).await;
                let row = concurrency_row(level, &samples, peak, self.settings.step);
                tracing::info!(provider = %target.provider, model, level, requests = row.requests, peak = row.peak_in_flight, failed_share = row.failed_share, "concurrency step");
                all.extend(samples);
                let stop = row.requests > 0 && row.failed_share >= self.settings.stop_error_rate;
                concurrency.push(row);
                if stop {
                    break;
                }
            }
        }
        let max_clean_concurrency =
            concurrency.iter().filter(|r| r.requests > 0 && r.failed_share < CLEAN_SHARE).map(|r| r.level).max();

        let retry = if self.runs(Phase::Retry) && self.settle().await {
            let (report, samples) = self.retry(target, model).await;
            all.extend(samples);
            Some(report)
        } else {
            None
        };

        let mut error_samples = BTreeMap::new();
        for s in &all {
            if let Some(e) = &s.error {
                error_samples.entry(s.class).or_insert_with(|| e.clone());
            }
        }
        ModelReport {
            model: model.to_owned(),
            requests: all.len(),
            replies: count_classes(&all),
            ttft_ms: dist(all.iter().filter_map(|s| s.ttft).map(millis)),
            tokens_per_sec: dist(all.iter().filter_map(|s| s.tokens_per_sec)),
            speed,
            rate,
            sustained_rps,
            max_accepted_rps,
            concurrency,
            max_clean_concurrency,
            retry,
            error_samples,
        }
    }
}

pub(crate) async fn run(cli: &crate::Cli, args: &BenchArgs) -> Result<ExitCode> {
    let settings = Settings::from_args(args)?;
    let cfg = crate::load_config(cli)?;
    let env = Env::new(crate::read_env_files(&cli.env_file)?);
    let targets = targets(&cfg, &env, &args.providers, &args.models)?;
    let models: usize = targets.iter().map(|t| t.models.len()).sum();
    crate::report(&format!(
        "Measuring {models} model(s) on {} provider(s), at most {} requests. Ctrl-C stops early; the report is \
         still written.",
        targets.len(),
        settings.max_requests
    ));
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let signal = tokio::spawn(async move {
        crate::wait_for_signal().await;
        stop.cancel();
    });
    let report = bench(targets, settings, cancel).await;
    signal.abort();
    write_report(&args.out, &report)?;
    crate::output(&summary(&report, &args.out))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
#[path = "bench_tests.rs"]
mod tests;
