//! What the bench is asked to measure, and the settings that follow.

use anyhow::{Result, bail};
use clap::{Args, ValueEnum};
use serde::Serialize;
use std::path::PathBuf;
use std::time::Duration;

/// What to measure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Speed,
    Rate,
    Concurrency,
    Retry,
}

#[derive(Args)]
pub(crate) struct BenchArgs {
    /// A provider to measure (its id in andaime.toml); repeat for more. Default: all of them.
    #[arg(long = "provider", value_name = "ID")]
    pub(super) providers: Vec<String>,
    /// A model to measure on each provider; repeat for more. Default: each provider's `model`
    /// and `fast_model`.
    #[arg(long = "model", value_name = "MODEL")]
    pub(super) models: Vec<String>,
    /// The phases to run.
    #[arg(long, value_enum, value_delimiter = ',', default_value = "speed,rate,concurrency,retry")]
    pub(super) phases: Vec<Phase>,
    /// How long each rate and concurrency step runs: 20s, 1m, 500ms.
    #[arg(long, default_value = "20s", value_parser = parse_duration)]
    pub(super) duration: Duration,
    /// A quiet time before each step, so the provider's limits recover from the last one.
    #[arg(long, default_value = "5s", value_parser = parse_duration)]
    pub(super) pause: Duration,
    /// Offered request starts per second for the rate test, in order.
    #[arg(long, value_delimiter = ',', default_value = "1,2,3,4")]
    pub(super) rates: Vec<f64>,
    /// Streams at once for the concurrency test, in order.
    #[arg(long, value_delimiter = ',', default_value = "1,2,4,8,16")]
    pub(super) ramp: Vec<u32>,
    /// Requests the speed test sends.
    #[arg(long, default_value_t = 5)]
    pub(super) samples: u32,
    /// Output tokens per request in the speed and concurrency tests.
    #[arg(long, default_value_t = 256)]
    pub(super) max_tokens: u32,
    /// A ramp stops after a step in which at least this share of requests failed.
    #[arg(long, default_value_t = 0.5)]
    pub(super) stop_error_rate: f64,
    /// The most requests the whole run sends.
    #[arg(long, default_value_t = 2000)]
    pub(super) max_requests: u64,
    /// Where the JSON report goes.
    #[arg(long, default_value = "bench-report.json")]
    pub(super) out: PathBuf,
}

/// `20s`, `1m`, `1500ms`, or plain seconds.
pub(super) fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let (number, unit) = match text.find(|c: char| c.is_ascii_alphabetic()) {
        Some(at) => text.split_at(at),
        None => (text, "s"),
    };
    let value: f64 =
        number.trim().parse().map_err(|_| format!("{text:?} is not a duration such as 20s, 1m or 500ms"))?;
    let secs = match unit {
        "ms" => value / 1000.0,
        "s" => value,
        "m" => value * 60.0,
        _ => return Err(format!("{text:?}: use ms, s or m")),
    };
    Duration::try_from_secs_f64(secs).map_err(|_| format!("{text:?} must be a duration of zero or more"))
}

/// The run's settings, as the report records them.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Settings {
    pub(crate) phases: Vec<Phase>,
    pub(crate) step_secs: f64,
    #[serde(skip)]
    pub(crate) step: Duration,
    pub(crate) pause_secs: f64,
    #[serde(skip)]
    pub(crate) pause: Duration,
    pub(crate) rates: Vec<f64>,
    pub(crate) ramp: Vec<u32>,
    pub(crate) samples: u32,
    pub(crate) max_tokens: u32,
    pub(crate) stop_error_rate: f64,
    pub(crate) max_requests: u64,
}

impl Settings {
    pub(super) fn from_args(args: &BenchArgs) -> Result<Self> {
        if args.duration.is_zero() {
            bail!("--duration: must be more than zero");
        }
        if let Some(rate) = args.rates.iter().find(|r| !(r.is_finite() && **r > 0.0)) {
            bail!("--rates: {rate} is not a positive number of starts per second");
        }
        if args.ramp.contains(&0) {
            bail!("--ramp: every level must be at least 1");
        }
        if !(0.0..=1.0).contains(&args.stop_error_rate) {
            bail!("--stop-error-rate: must be between 0 and 1");
        }
        if args.max_tokens == 0 {
            bail!("--max-tokens: must be at least 1");
        }
        Ok(Self {
            phases: args.phases.clone(),
            step_secs: args.duration.as_secs_f64(),
            step: args.duration,
            pause_secs: args.pause.as_secs_f64(),
            pause: args.pause,
            rates: args.rates.clone(),
            ramp: args.ramp.clone(),
            samples: args.samples,
            max_tokens: args.max_tokens,
            stop_error_rate: args.stop_error_rate,
            max_requests: args.max_requests,
        })
    }
}
