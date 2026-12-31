//! One request to a provider: what it asks for, how long it took, and how the answer went.

use andaime_agent::{BadKind, Collected, classify, classify_start, collect};
use andaime_core::{ChatMessage, ChatRequest, StreamEvent, ToolChoice, ToolSpec};
use andaime_provider::{EventStream, Provider, ProviderError};
use futures::StreamExt;
use serde::Serialize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Longest error text kept as a sample, in characters.
const MAX_SAMPLE_CHARS: usize = 200;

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
    pub(super) fn of(kind: BadKind) -> Self {
        match kind {
            BadKind::Failed => Self::Failed,
            BadKind::Refused => Self::Refused,
            BadKind::Overflow | BadKind::Cut => Self::Overflow,
            BadKind::Dropped | BadKind::LongLost => Self::Dropped,
            BadKind::Empty => Self::Empty,
            BadKind::Lazy => Self::Lazy,
            BadKind::Filtered => Self::Filtered,
            BadKind::Truncated => Self::Truncated,
            BadKind::Runaway => Self::Runaway,
            BadKind::ModelLimited => Self::ModelLimited,
            BadKind::Unavailable => Self::Refused,
        }
    }

    pub(super) fn of_error(error: &ProviderError) -> Self {
        if error.is_rate_limited() {
            Self::RateLimited
        } else if error.is_model_limited() {
            Self::ModelLimited
        } else {
            Self::of(classify_start(error).kind)
        }
    }

    /// The provider failed the request, as opposed to the model answering badly.
    pub(super) fn is_failure(self) -> bool {
        matches!(self, Self::RateLimited | Self::ModelLimited | Self::Refused | Self::Failed | Self::Dropped)
    }

    pub(super) fn name(self) -> &'static str {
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
pub(super) struct Sample {
    pub(super) class: Class,
    /// When it started, from the start of its step.
    pub(super) at: Duration,
    pub(super) ended: Instant,
    /// The response headers said 200.
    pub(super) started_stream: bool,
    /// From the request to its first output.
    pub(super) ttft: Option<Duration>,
    pub(super) latency: Duration,
    pub(super) output_tokens: u64,
    pub(super) total_tokens: u64,
    pub(super) tokens_per_sec: Option<f64>,
    pub(super) retry_after: Option<Duration>,
    pub(super) error: Option<String>,
}

/// Sends `req` and reads the answer to its end.
pub(super) async fn measure(
    provider: &dyn Provider,
    req: ChatRequest,
    cancel: &CancellationToken,
    origin: Instant,
) -> Sample {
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

/// A request that asks for one tool call, its note about `words` long. The number makes every
/// prompt different, so no prompt cache shortens the first token.
pub(super) fn bench_request(model: &str, n: u64, max_tokens: u32, words: u32) -> ChatRequest {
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
