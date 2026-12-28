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

use andaime_agent::{BadKind, Collected, classify, classify_start, collect};
use andaime_controller::config::{Config, Env};
use andaime_core::{ChatMessage, ChatRequest, StreamEvent, ToolChoice, ToolSpec};
use andaime_provider::{
    EventStream, Lane, Limiter, LimiterSnapshot, OpenAiClient, OpenAiConfig, Provider, ProviderError, Secret,
    estimate_tokens,
};
use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use futures::StreamExt;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Requests the rate test keeps open at once. Past it the bench, not the provider, would be the
/// limit, so the row says the client was saturated.
const MAX_RATE_IN_FLIGHT: usize = 64;
/// A step whose share of failures stays under this counts as clean.
const CLEAN_SHARE: f64 = 0.02;
/// Output tokens the rate test and the retry test ask for: they measure starts, not speed.
const SHORT_MAX_TOKENS: u32 = 32;
/// The most requests the retry test sends at once to provoke a 429.
const MAX_BURST: u32 = 32;
/// The longest `Retry-After` the retry test waits out.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(120);
/// How long after the `Retry-After` the second probe goes.
const RETRY_MARGIN: Duration = Duration::from_millis(100);
/// Longest error text kept as a sample, in characters.
const MAX_SAMPLE_CHARS: usize = 200;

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
    providers: Vec<String>,
    /// A model to measure on each provider; repeat for more. Default: each provider's `model`
    /// and `fast_model`.
    #[arg(long = "model", value_name = "MODEL")]
    models: Vec<String>,
    /// The phases to run.
    #[arg(long, value_enum, value_delimiter = ',', default_value = "speed,rate,concurrency,retry")]
    phases: Vec<Phase>,
    /// How long each rate and concurrency step runs: 20s, 1m, 500ms.
    #[arg(long, default_value = "20s", value_parser = parse_duration)]
    duration: Duration,
    /// A quiet time before each step, so the provider's limits recover from the last one.
    #[arg(long, default_value = "5s", value_parser = parse_duration)]
    pause: Duration,
    /// Offered request starts per second for the rate test, in order.
    #[arg(long, value_delimiter = ',', default_value = "1,2,3,4")]
    rates: Vec<f64>,
    /// Streams at once for the concurrency test, in order.
    #[arg(long, value_delimiter = ',', default_value = "1,2,4,8,16")]
    ramp: Vec<u32>,
    /// Requests the speed test sends.
    #[arg(long, default_value_t = 5)]
    samples: u32,
    /// Output tokens per request in the speed and concurrency tests.
    #[arg(long, default_value_t = 256)]
    max_tokens: u32,
    /// A ramp stops after a step in which at least this share of requests failed.
    #[arg(long, default_value_t = 0.5)]
    stop_error_rate: f64,
    /// The most requests the whole run sends.
    #[arg(long, default_value_t = 2000)]
    max_requests: u64,
    /// Where the JSON report goes.
    #[arg(long, default_value = "bench-report.json")]
    out: PathBuf,
}

/// `20s`, `1m`, `1500ms`, or plain seconds.
fn parse_duration(text: &str) -> Result<Duration, String> {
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
    fn from_args(args: &BenchArgs) -> Result<Self> {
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

/// One provider to measure.
pub(crate) struct Target {
    provider: String,
    account: String,
    host: String,
    models: Vec<String>,
    client: Arc<OpenAiClient>,
    limiter: Arc<Limiter>,
}

/// The providers to measure, from the config: `only` picks some (default all), `models`
/// replaces each one's own. Every provider of one account shares one limiter.
pub(crate) fn targets(cfg: &Config, env: &Env, only: &[String], models: &[String]) -> Result<Vec<Target>> {
    if cfg.providers.is_empty() {
        bail!("andaime.toml has no [providers]: pass --config with the providers to measure");
    }
    if let Some(unknown) = only.iter().find(|id| !cfg.providers.contains_key(*id)) {
        let known: Vec<&str> = cfg.providers.keys().map(String::as_str).collect();
        bail!("no provider {unknown:?} in andaime.toml (it has {})", known.join(", "));
    }
    let mut limiters: BTreeMap<String, Arc<Limiter>> = BTreeMap::new();
    let mut out = Vec::new();
    for (id, p) in cfg.providers.iter().filter(|(id, _)| only.is_empty() || only.contains(id)) {
        let base_url = p.base_url(env).with_context(|| match &p.base_url_env {
            Some(name) => format!("providers.{id}: the variable {name} (its base_url_env) is not set"),
            None => format!("providers.{id}: no base_url"),
        })?;
        let api_key = match &p.api_key_env {
            Some(name) => Some(Secret::new(
                env.get(name)
                    .with_context(|| format!("providers.{id}: the variable {name} (its api_key_env) is not set"))?,
            )),
            None => None,
        };
        let client = OpenAiClient::new(OpenAiConfig { api_key, ..OpenAiConfig::new(id.clone(), base_url.clone()) })
            .with_context(|| format!("providers.{id}"))?;
        let account = p.account_id(id).to_owned();
        let limiter = if let Some(limiter) = limiters.get(&account) {
            Arc::clone(limiter)
        } else {
            let limiter =
                Limiter::new(account.clone(), p.limits.clone()).with_context(|| format!("providers.{id}.limits"))?;
            limiters.insert(account.clone(), Arc::clone(&limiter));
            limiter
        };
        let models = if models.is_empty() {
            std::iter::once(p.model.clone()).chain(p.fast_model.clone()).filter(|m| !m.is_empty()).collect()
        } else {
            models.to_vec()
        };
        let host = reqwest::Url::parse(&base_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| u.port().map_or_else(|| h.to_owned(), |port| format!("{h}:{port}"))))
            .unwrap_or_else(|| "?".to_owned());
        out.push(Target { provider: id.clone(), account, host, models, client: Arc::new(client), limiter });
    }
    Ok(out)
}

/// How one answer went, as an agent would see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Class {
    /// A complete tool call: what the bench asks for.
    Good,
    /// Text without a tool call.
    Lazy,
    /// No text and no tool call.
    Empty,
    /// The stream broke after output had started.
    Dropped,
    /// Stopped by the content filter.
    Filtered,
    /// Cut off by the output limit.
    Truncated,
    /// Ran on past any useful length.
    Runaway,
    /// The prompt was too long, or came to the model only in part.
    Overflow,
    /// 429 (or 529) for the account.
    RateLimited,
    /// The model's shared capacity was used up.
    ModelLimited,
    /// Refused for the request or the key (another 4xx).
    Refused,
    /// Failed before any output: a 5xx, a broken connection, a timeout.
    Failed,
}

impl Class {
    fn of(kind: BadKind) -> Self {
        match kind {
            BadKind::Failed => Self::Failed,
            BadKind::Refused => Self::Refused,
            BadKind::Overflow | BadKind::Cut => Self::Overflow,
            BadKind::Dropped => Self::Dropped,
            BadKind::Empty => Self::Empty,
            BadKind::Lazy => Self::Lazy,
            BadKind::Filtered => Self::Filtered,
            BadKind::Truncated => Self::Truncated,
            BadKind::Runaway => Self::Runaway,
            BadKind::ModelLimited => Self::ModelLimited,
            BadKind::Unavailable => Self::Refused,
        }
    }

    fn of_error(error: &ProviderError) -> Self {
        if error.is_rate_limited() {
            Self::RateLimited
        } else if error.is_model_limited() {
            Self::ModelLimited
        } else {
            Self::of(classify_start(error).kind)
        }
    }

    /// The provider failed the request, as opposed to the model answering badly.
    fn is_failure(self) -> bool {
        matches!(self, Self::RateLimited | Self::ModelLimited | Self::Refused | Self::Failed | Self::Dropped)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::Lazy => "lazy",
            Self::Empty => "empty",
            Self::Dropped => "dropped",
            Self::Filtered => "filtered",
            Self::Truncated => "truncated",
            Self::Runaway => "runaway",
            Self::Overflow => "overflow",
            Self::RateLimited => "429",
            Self::ModelLimited => "model limit",
            Self::Refused => "refused",
            Self::Failed => "failed",
        }
    }
}

/// One request, measured.
#[derive(Clone, Debug)]
struct Sample {
    class: Class,
    /// When it started, from the start of its step.
    at: Duration,
    ended: Instant,
    /// The response headers said 200.
    started_stream: bool,
    /// From the request to its first output.
    ttft: Option<Duration>,
    latency: Duration,
    output_tokens: u64,
    total_tokens: u64,
    tokens_per_sec: Option<f64>,
    retry_after: Option<Duration>,
    error: Option<String>,
}

/// Sends `req` and reads the answer to its end.
async fn measure(provider: &dyn Provider, req: ChatRequest, cancel: &CancellationToken, origin: Instant) -> Sample {
    let t0 = Instant::now();
    let failed = |error: &ProviderError| Sample {
        class: Class::of_error(error),
        at: t0.saturating_duration_since(origin),
        ended: Instant::now(),
        started_stream: false,
        ttft: None,
        latency: t0.elapsed(),
        output_tokens: 0,
        total_tokens: 0,
        tokens_per_sec: None,
        retry_after: error.retry_after(),
        error: Some(error.to_string().chars().take(MAX_SAMPLE_CHARS).collect()),
    };
    let stream = match provider.stream(req, cancel.clone()).await {
        Ok(stream) => stream,
        Err(error) => return failed(&error),
    };
    let first: Arc<OnceLock<Instant>> = Arc::new(OnceLock::new());
    let mark = Arc::clone(&first);
    let events: EventStream = stream
        .inspect(move |event| {
            if matches!(
                event,
                Ok(StreamEvent::TextDelta { .. }
                    | StreamEvent::ReasoningDelta { .. }
                    | StreamEvent::ToolCallStart { .. }
                    | StreamEvent::ToolCallArgsDelta { .. })
            ) {
                let _ = mark.set(Instant::now());
            }
        })
        .boxed();
    let collected = collect(events, |_| {}).await;
    let ended = Instant::now();
    let (reply, error) = match &collected {
        Collected::Done(reply) | Collected::Runaway(reply) => (reply, None),
        Collected::Failed { error, partial } => (partial, Some(error)),
    };
    let chars = reply.text.chars().count()
        + reply.reasoning.chars().count()
        + reply.calls.iter().map(|c| c.arguments.chars().count()).sum::<usize>();
    let estimate = u64::try_from(chars.div_ceil(4)).unwrap_or(u64::MAX);
    let output_tokens = reply.usage.map_or(estimate, |u| if u.output_tokens > 0 { u.output_tokens } else { estimate });
    let total_tokens = reply.usage.map_or(output_tokens, |u| u.total().max(output_tokens));
    let ttft = first.get().map(|at| at.saturating_duration_since(t0));
    let generating = first.get().map(|at| ended.saturating_duration_since(*at));
    let tokens_per_sec = generating
        .filter(|d| *d >= Duration::from_millis(20) && output_tokens >= 2)
        .map(|d| output_tokens as f64 / d.as_secs_f64());
    let (error_class, retry_after, error_text) = match error {
        Some(e) => {
            (Some(Class::of_error(e)), e.retry_after(), Some(e.to_string().chars().take(MAX_SAMPLE_CHARS).collect()))
        }
        None => (None, None, None),
    };
    let class = match classify(collected) {
        Ok(_) => Class::Good,
        // A 429 or a model limit inside the stream says more than "dropped".
        Err(_) if matches!(error_class, Some(Class::RateLimited | Class::ModelLimited)) => {
            error_class.unwrap_or(Class::Failed)
        }
        Err(bad) => Class::of(bad.kind),
    };
    Sample {
        class,
        at: t0.saturating_duration_since(origin),
        ended,
        started_stream: true,
        ttft,
        latency: ended.saturating_duration_since(t0),
        output_tokens,
        total_tokens,
        tokens_per_sec,
        retry_after,
        error: error_text.or_else(|| (class != Class::Good).then(|| class.name().to_owned())),
    }
}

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

/// A request that asks for one tool call, its note about `words` long. The number makes every
/// prompt different, so no prompt cache shortens the first token.
fn bench_request(model: &str, n: u64, max_tokens: u32, words: u32) -> ChatRequest {
    ChatRequest {
        model: model.to_owned(),
        system: "You are taking part in a speed test of model providers. Do exactly what the user asks, at once."
            .to_owned(),
        messages: vec![ChatMessage::user_text(format!(
            "(request {n}) Call the `record` tool once, now. Its `note` is about {words} words on how scaffolding \
             is used on a building site."
        ))],
        tools: vec![ToolSpec {
            name: "record".to_owned(),
            description: "Record a note.".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"note": {"type": "string", "description": "The note"}},
                "required": ["note"]
            }),
        }],
        max_tokens: Some(max_tokens),
        temperature: None,
        tool_choice: ToolChoice::Auto,
    }
}

/// Spread over a set of values.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(crate) struct Dist {
    pub(crate) n: usize,
    pub(crate) p50: f64,
    pub(crate) p95: f64,
    pub(crate) max: f64,
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn dist(values: impl IntoIterator<Item = f64>) -> Option<Dist> {
    let mut values: Vec<f64> = values.into_iter().filter(|v| v.is_finite()).collect();
    values.sort_by(f64::total_cmp);
    let last = values.len().checked_sub(1)?;
    let at = |pct: usize| values.get(last * pct / 100).copied().map_or(0.0, round3);
    Some(Dist { n: values.len(), p50: at(50), p95: at(95), max: at(100) })
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn count_classes<'a>(samples: impl IntoIterator<Item = &'a Sample>) -> BTreeMap<Class, u64> {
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
        let est = estimate_tokens(&req);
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

    async fn speed(&self, target: &Target, model: &str) -> Vec<Sample> {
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
    async fn rate_step(&self, target: &Arc<Target>, model: &str, offered: f64) -> (Vec<Sample>, u64) {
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
    async fn concurrency_step(self: &Arc<Self>, target: &Arc<Target>, model: &str, level: u32) -> (Vec<Sample>, u32) {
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
    async fn retry(&self, target: &Arc<Target>, model: &str) -> (RetryReport, Vec<Sample>) {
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

fn rate_row(offered: f64, samples: &[Sample], saturated: u64, step: Duration) -> RateRow {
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

fn concurrency_row(level: u32, samples: &[Sample], peak: u32, step: Duration) -> ConcurrencyRow {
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

/// The report as text for the terminal.
pub(crate) fn summary(report: &Report, out: &Path) -> String {
    let models: usize = report.providers.iter().map(|p| p.models.len()).sum();
    let mut s = format!(
        "Bench: {} provider(s), {models} model(s), {} requests in {:.0} s. Report: {}",
        report.providers.len(),
        report.requests,
        report.seconds,
        out.display()
    );
    if let Some(why) = &report.stopped_early {
        let _ = write!(s, "\nStopped early: {why}.");
    }
    let secs = |ms: f64| format!("{:.2} s", ms / 1000.0);
    for p in &report.providers {
        let _ = write!(s, "\n\n{} (account {}, {})", p.provider, p.account, p.host);
        for m in &p.models {
            let _ = write!(s, "\n  {}", m.model);
            if let Some(speed) = &m.speed {
                let ttft = speed.ttft_ms.map_or("-".into(), |d| format!("p50 {}, p95 {}", secs(d.p50), secs(d.p95)));
                let rate = speed.tokens_per_sec.map_or("-".into(), |d| format!("{:.1} tok/s p50", d.p50));
                let _ = write!(s, "\n    speed        first token {ttft} · {rate} ({} samples)", speed.samples);
            }
            if !m.rate.is_empty() {
                let steps: Vec<String> = m
                    .rate
                    .iter()
                    .map(|r| {
                        if r.limited_share < CLEAN_SHARE {
                            format!("{}/s ok", r.offered_rps)
                        } else {
                            format!("{}/s {:.0}% 429", r.offered_rps, r.limited_share * 100.0)
                        }
                    })
                    .collect();
                let sustained = m.sustained_rps.map_or("none clean".into(), |r| format!("sustains {r}/s"));
                let accepted = m.max_accepted_rps.map_or(String::new(), |r| format!(", accepted at most {r:.2}/s"));
                let _ = write!(s, "\n    rate         {} → {sustained}{accepted}", steps.join(" · "));
            }
            if !m.concurrency.is_empty() {
                let steps: Vec<String> = m
                    .concurrency
                    .iter()
                    .map(|r| {
                        let how = if r.failed_share < CLEAN_SHARE {
                            "ok".to_owned()
                        } else {
                            format!("{:.0}% failed", r.failed_share * 100.0)
                        };
                        format!("{} {how} (peak {})", r.level, r.peak_in_flight)
                    })
                    .collect();
                let clean = m.max_clean_concurrency.map_or("none clean".into(), |c| format!("{c} clean"));
                let _ = write!(s, "\n    concurrency  {} → {clean}", steps.join(" · "));
            }
            if let Some(r) = &m.retry {
                let line = match (r.retry_after_ms, &r.note) {
                    (Some(ms), note) => {
                        let probe = |c: Option<Class>| c.map_or("not sent", Class::name);
                        let mut line = format!(
                            "429 said wait {}; at half of it: {}; after it: {}",
                            secs(ms),
                            probe(r.early),
                            probe(r.honored)
                        );
                        if let Some(note) = note {
                            let _ = write!(line, " ({note})");
                        }
                        line
                    }
                    (None, Some(note)) => note.clone(),
                    (None, None) => "-".to_owned(),
                };
                let _ = write!(s, "\n    retry-after  {line}");
            }
            let replies: Vec<String> = m.replies.iter().map(|(c, n)| format!("{} {n}", c.name())).collect();
            let _ = write!(s, "\n    replies      {}: {}", m.requests, replies.join(" · "));
        }
        let l = &p.limiter;
        let cut = l.last_cut.map_or(String::new(), |c| format!(", last cut {:.2}→{:.2}/s", c.from_rps, c.to_rps));
        let _ = write!(s, "\n  limiter: {:.2}/s now (max {}), {} × 429{cut}", l.rps, l.max_rps, l.rate_limited);
    }
    s
}

fn write_report(path: &Path, report: &Report) -> Result<()> {
    let json = serde_json::to_vec_pretty(report).context("encoding the report")?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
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
mod tests {
    use super::*;
    use andaime_fake::{FakeHandle, FakeServer, Fault, FaultKind, Reply, Rule, Script, StartLimit, TEST_KEY};
    use std::collections::HashMap;

    const KEY_VAR: &str = "ANDAIME_BENCH_TEST_KEY";

    /// A config with one provider on `fake`, limited to `max_rps` starts a second.
    fn config(fake: &FakeHandle, max_rps: f64, burst: u32) -> (Config, Env) {
        let text = format!(
            "[providers.fake]\nbase_url = \"{}\"\napi_key_env = \"{KEY_VAR}\"\nmodel = \"fake-large\"\n\
             [providers.fake.limits]\nmax_rps = {max_rps:.1}\nburst = {burst}\n",
            fake.base_url()
        );
        let env = Env::new(HashMap::from([(KEY_VAR.to_owned(), TEST_KEY.to_owned())]));
        (Config::parse(&text).unwrap(), env)
    }

    fn settings(phases: &[Phase]) -> Settings {
        let step = Duration::from_millis(1000);
        Settings {
            phases: phases.to_vec(),
            step_secs: step.as_secs_f64(),
            step,
            pause_secs: 0.3,
            pause: Duration::from_millis(300),
            rates: vec![1.0, 60.0],
            ramp: vec![1, 2, 6],
            samples: 3,
            max_tokens: 64,
            stop_error_rate: 0.95,
            max_requests: 500,
        }
    }

    fn record() -> Reply {
        Reply::call("record", serde_json::json!({"note": "Scaffolding holds workers and materials up the walls."}))
    }

    async fn run_on(script: Script, phases: &[Phase], max_rps: f64, burst: u32) -> (Report, FakeHandle) {
        let (_, fake) = FakeServer::start(script).await.unwrap();
        let (cfg, env) = config(&fake, max_rps, burst);
        let targets = targets(&cfg, &env, &[], &[]).unwrap();
        let report = bench(targets, settings(phases), CancellationToken::new()).await;
        (report, fake)
    }

    #[tokio::test]
    async fn every_phase_measures_a_fake_provider() {
        let mut script = Script {
            start_limit: Some(StartLimit { per_sec: 20.0, burst: 10, retry_after_secs: None }),
            concurrency_limit: Some(2),
            rules: vec![Rule::new("record").reply(record())],
            ..Script::default()
        };
        script.stream.first_token_ms = 400;
        script.stream.tokens_per_sec = 300.0;
        let (report, fake) =
            run_on(script, &[Phase::Speed, Phase::Rate, Phase::Concurrency, Phase::Retry], 10.0, 4).await;
        let m = &report.providers[0].models[0];
        assert_eq!(m.model, "fake-large");

        let speed = m.speed.as_ref().unwrap();
        assert_eq!((speed.samples, speed.replies.get(&Class::Good)), (3, Some(&3)));
        assert!(speed.ttft_ms.unwrap().p50 >= 400.0, "{speed:?}");
        let rate = speed.tokens_per_sec.unwrap().p50;
        // Told 300 a second: a busy machine reads them later, never much sooner.
        assert!((30.0..600.0).contains(&rate), "{speed:?}");

        assert_eq!(m.rate.len(), 2);
        assert_eq!((m.rate[0].started, m.rate[0].rate_limited), (1, 0), "{:?}", m.rate[0]);
        assert!(m.rate[1].rate_limited > 20, "{:?}", m.rate[1]);
        assert_eq!(m.sustained_rps, Some(1.0));

        let levels: Vec<(u32, f64)> = m.concurrency.iter().map(|r| (r.level, r.failed_share)).collect();
        assert_eq!(levels[..2], [(1, 0.0), (2, 0.0)], "{:?}", m.concurrency);
        assert!(m.concurrency[2].replies.get(&Class::RateLimited).is_some_and(|n| *n > 0), "{:?}", m.concurrency[2]);
        assert!(m.concurrency[1].peak_in_flight <= 2 && m.concurrency[2].peak_in_flight >= 3, "{:?}", m.concurrency);
        assert_eq!(m.max_clean_concurrency, Some(2));

        let retry = m.retry.as_ref().unwrap();
        assert!(retry.rate_limited > 0, "{retry:?}");
        assert_eq!(retry.retry_after_ms, Some(1000.0));
        assert_eq!(retry.honored, Some(Class::Good), "{retry:?}");

        assert_eq!(report.requests, fake.stats().requests);
        assert_eq!(m.requests, usize::try_from(report.requests).unwrap());
        assert!(report.stopped_early.is_none());
        assert!(report.providers[0].limiter.rate_limited > 0, "the concurrency 429s reached the limiter");
    }

    #[tokio::test]
    async fn bad_replies_are_counted_per_model() {
        let script = Script {
            faults: vec![
                Fault::new(FaultKind::Lazy).on([1]),
                Fault::new(FaultKind::Empty).on([2]),
                Fault { after_chunks: Some(3), ..Fault::new(FaultKind::Drop) }.on([3]),
                Fault::new(FaultKind::Length).on([4]),
                Fault::new(FaultKind::ContentFilter).on([5]),
                Fault::http(503).on([6]),
            ],
            rules: vec![Rule::new("record").reply(Reply { text: Some("Recording.".into()), ..record() })],
            ..Script::default()
        };
        let mut settings = settings(&[Phase::Speed]);
        settings.samples = 7;
        let (_, fake) = FakeServer::start(script).await.unwrap();
        let (cfg, env) = config(&fake, 50.0, 10);
        let report = bench(targets(&cfg, &env, &[], &[]).unwrap(), settings, CancellationToken::new()).await;
        let replies = &report.providers[0].models[0].replies;
        let expect: BTreeMap<Class, u64> = [
            (Class::Lazy, 1),
            (Class::Empty, 1),
            (Class::Dropped, 1),
            (Class::Truncated, 1),
            (Class::Filtered, 1),
            (Class::Failed, 1),
            (Class::Good, 1),
        ]
        .into();
        assert_eq!(*replies, expect);
        let samples = &report.providers[0].models[0].error_samples;
        assert!(samples[&Class::Failed].contains("503"), "{samples:?}");
    }

    #[tokio::test]
    async fn the_budget_caps_the_run_and_the_output_never_shows_the_key() {
        let leak = Fault { message: Some(format!("upstream echoed {TEST_KEY}")), ..Fault::http(500) }.on([2]);
        let script =
            Script { faults: vec![leak], rules: vec![Rule::new("record").reply(record())], ..Script::default() };
        let (_, fake) = FakeServer::start(script).await.unwrap();
        let (cfg, env) = config(&fake, 50.0, 10);
        let mut settings = settings(&[Phase::Speed, Phase::Rate]);
        settings.samples = 10;
        settings.max_requests = 4;
        let report = bench(targets(&cfg, &env, &[], &[]).unwrap(), settings, CancellationToken::new()).await;
        assert_eq!(report.requests, 4);
        assert_eq!(fake.stats().requests, 4);
        assert!(report.stopped_early.as_deref().unwrap().contains("budget"), "{:?}", report.stopped_early);
        let json = serde_json::to_string(&report).unwrap();
        let text = summary(&report, Path::new("bench-report.json"));
        assert!(json.contains("<redacted>"), "the echoed key was kept, masked: {json}");
        assert!(!json.contains(TEST_KEY) && !text.contains(TEST_KEY));
        assert!(text.contains("fake (account fake, 127.0.0.1:"), "{text}");
        assert!(text.contains("Stopped early"), "{text}");
    }

    #[tokio::test]
    async fn cancelling_stops_the_run() {
        let (_, fake) = FakeServer::start(Script::default()).await.unwrap();
        let (cfg, env) = config(&fake, 50.0, 10);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let report = bench(targets(&cfg, &env, &[], &[]).unwrap(), settings(&[Phase::Speed]), cancel).await;
        assert_eq!(report.requests, 0);
        assert_eq!(report.stopped_early.as_deref(), Some("interrupted"));
    }

    #[test]
    fn targets_come_from_the_config() {
        let text = "[providers.a]\nbase_url = \"https://api.example.com:8443/v1\"\napi_key_env = \"A_KEY\"\nmodel = \"big\"\n\
                    fast_model = \"small\"\naccount = \"shared\"\n\
                    [providers.b]\nbase_url = \"https://b.example.com/v1\"\nmodel = \"other\"\naccount = \"shared\"\n";
        let cfg = Config::parse(text).unwrap();
        let env = Env::new(HashMap::from([("A_KEY".to_owned(), "sk-a-secret".to_owned())]));
        let all = targets(&cfg, &env, &[], &[]).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(
            (all[0].host.as_str(), all[0].models.clone()),
            ("api.example.com:8443", vec!["big".into(), "small".into()])
        );
        assert!(Arc::ptr_eq(&all[0].limiter, &all[1].limiter), "one limiter per account");
        let only = targets(&cfg, &env, &["b".into()], &["m1".into()]).unwrap();
        assert_eq!((only.len(), only[0].models.clone()), (1, vec!["m1".to_owned()]));
        let e = targets(&cfg, &env, &["zz".into()], &[]).err().unwrap().to_string();
        assert!(e.contains("\"zz\"") && e.contains("a, b"), "{e}");
        let e = targets(&cfg, &Env::new(HashMap::new()), &["a".into()], &[]).err().unwrap().to_string();
        assert!(e.contains("A_KEY") && !e.contains("secret"), "{e}");
        assert!(targets(&Config::default(), &env, &[], &[]).is_err());
    }

    #[test]
    fn durations_and_distributions() {
        assert_eq!(parse_duration("20s"), Ok(Duration::from_secs(20)));
        assert_eq!(parse_duration("1m"), Ok(Duration::from_secs(60)));
        assert_eq!(parse_duration("1500ms"), Ok(Duration::from_millis(1500)));
        assert_eq!(parse_duration("2.5"), Ok(Duration::from_millis(2500)));
        assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
        assert!(parse_duration("-1s").is_err() && parse_duration("5h").is_err() && parse_duration("soon").is_err());
        assert_eq!(dist([3.0, 1.0, 2.0, f64::NAN]), Some(Dist { n: 3, p50: 2.0, p95: 2.0, max: 3.0 }));
        assert_eq!(dist(Vec::new()), None);
        let many = dist((1..=100).map(f64::from)).unwrap();
        assert_eq!((many.p50, many.p95, many.max), (50.0, 95.0, 100.0));
    }
}
