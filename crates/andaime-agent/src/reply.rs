//! Reading one model answer off its stream, and deciding whether it is a good turn.
//!
//! A good turn ends in at least one complete tool call. Everything else is a bad turn of some
//! [`BadKind`], to be thrown away and redone.

use crate::ladder::BadKind;
use andaime_core::{FinishReason, StreamEvent, ToolCall, Usage};
use andaime_provider::{Arrived, Ceiling, EventStream, ProviderError};
use futures::StreamExt;
use std::time::Duration;

/// Characters of an answer without a tool call that its record quotes.
const QUOTED: usize = 200;

/// The most text one answer may write before it counts as a runaway (a repetition loop).
pub const MAX_REPLY_TEXT: usize = 256 * 1024;

/// Bytes of an answer, its thoughts among them, from which on its length counts as the reason that it broke off: over a
/// minute of it at the usual pace.
const LONG_ANSWER: usize = 16 * 1024;

/// One answer, as far as it got.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reply {
    pub text: String,
    pub reasoning: String,
    /// Calls in the order the model opened them, arguments exactly as written.
    pub calls: Vec<ToolCall>,
    pub usage: Option<Usage>,
    pub finish: Option<FinishReason>,
    /// Every byte of output that arrived (text, reasoning, tool calls), kept or not: what an
    /// answer without usage is billed for.
    pub arrived: usize,
}

impl Reply {
    /// Whether the model produced anything a person could see.
    #[must_use]
    pub fn produced(&self) -> bool {
        !self.text.is_empty() || !self.calls.is_empty()
    }
}

/// How reading the stream ended.
#[derive(Debug)]
pub enum Collected {
    /// The stream finished.
    Done(Reply),
    /// The stream failed; `partial` is what had arrived.
    Failed { error: ProviderError, partial: Reply },
    /// The answer passed [`MAX_REPLY_TEXT`] and was cut off here.
    Runaway(Reply),
}

impl Collected {
    /// The prompt tokens the provider counted for an answer that finished. 0 when it told none.
    ///
    /// Those read from its cache are among them. Only where there are more of those than of all, it
    /// counted them apart.
    #[must_use]
    pub fn prompt_tokens(&self) -> u64 {
        match self {
            Self::Done(reply) => reply.usage.map_or(0, |u| match u.cache_read_tokens {
                apart if apart > u.input_tokens => u.input_tokens.saturating_add(apart),
                _ => u.input_tokens,
            }),
            Self::Failed { .. } | Self::Runaway(_) => 0,
        }
    }

    /// What the answer was billed, at most, as far as it got: the usage the provider reported
    /// or, when it reported none, the request's [`Ceiling`] given what arrived. An answer that
    /// finished is billed what arrived; one cut short (a broken stream, a runaway, an abort) may
    /// have run on unseen, up to the request's `max_tokens`. `None` for a stream refused before
    /// any output ([`ProviderError::never_billed`]).
    #[must_use]
    pub fn billed(&self, ceiling: Ceiling) -> Option<Usage> {
        let reply = match self {
            Self::Done(reply) | Self::Runaway(reply) | Self::Failed { partial: reply, .. } => reply,
        };
        if reply.usage.is_some() {
            return reply.usage;
        }
        if let Self::Failed { error, partial } = self
            && partial.arrived == 0
            && partial.calls.is_empty()
            && error.never_billed()
        {
            return None;
        }
        let finished = matches!(self, Self::Done(_) | Self::Failed { error: ProviderError::EmptyReply, .. });
        Some(ceiling.unreported(Arrived { bytes: reply.arrived, calls: reply.calls.len(), finished }))
    }
}

/// Reads a stream to its end. `on_event` sees each event as it arrives, before it is added (for
/// watching an answer live); it must be cheap, as it runs for every delta.
pub async fn collect(mut events: EventStream, mut on_event: impl FnMut(&StreamEvent)) -> Collected {
    let mut reply = Reply::default();
    // Wire index → position in `reply.calls`.
    let mut slots: Vec<(u32, usize)> = Vec::new();
    while let Some(event) = events.next().await {
        if let Ok(e) = &event {
            on_event(e);
        }
        match event {
            Err(error) => return Collected::Failed { error, partial: reply },
            Ok(StreamEvent::TextDelta { text }) => {
                reply.arrived = reply.arrived.saturating_add(text.len());
                reply.text.push_str(&text);
                if reply.text.len() > MAX_REPLY_TEXT {
                    return Collected::Runaway(reply);
                }
            }
            Ok(StreamEvent::ReasoningDelta { text }) => {
                reply.arrived = reply.arrived.saturating_add(text.len());
                if reply.reasoning.len() < MAX_REPLY_TEXT {
                    reply.reasoning.push_str(&text);
                }
            }
            Ok(StreamEvent::ToolCallStart { index, id, name }) => {
                reply.arrived = reply.arrived.saturating_add(id.len()).saturating_add(name.len());
                slots.push((index, reply.calls.len()));
                reply.calls.push(ToolCall { id, name, arguments: String::new() });
            }
            Ok(StreamEvent::ToolCallArgsDelta { index, delta }) => {
                reply.arrived = reply.arrived.saturating_add(delta.len());
                let at = slots.iter().rev().find(|(i, _)| *i == index).map(|(_, at)| *at);
                if let Some(call) = at.and_then(|at| reply.calls.get_mut(at)) {
                    call.arguments.push_str(&delta);
                }
            }
            Ok(StreamEvent::Usage { usage }) => reply.usage = Some(usage),
            Ok(StreamEvent::Finish { reason }) => reply.finish = Some(reason),
        }
    }
    if reply.finish.is_none() {
        return Collected::Failed { error: ProviderError::Incomplete, partial: reply };
    }
    Collected::Done(reply)
}

/// A bad attempt: its kind, what the provider said, and how long it asked to wait.
#[derive(Clone, Debug, PartialEq)]
pub struct Bad {
    pub kind: BadKind,
    pub detail: String,
    pub retry_after: Option<Duration>,
    /// What had arrived, for the record (its usage still counts).
    pub usage: Option<Usage>,
}

impl Bad {
    fn new(kind: BadKind, detail: impl Into<String>) -> Self {
        Self { kind, detail: detail.into(), retry_after: None, usage: None }
    }
}

/// Classifies a request that failed before its stream started.
#[must_use]
pub fn classify_start(error: &ProviderError) -> Bad {
    let detail = error.to_string();
    let kind = if error.is_route_unavailable() {
        BadKind::Unavailable
    } else if matches!(error, ProviderError::ContextWindow(_)) {
        BadKind::Overflow
    } else if error.is_model_limited() {
        BadKind::ModelLimited
    } else if is_overflow(error) {
        BadKind::Overflow
    } else if error.may_fail_over() {
        BadKind::Failed
    } else {
        BadKind::Refused
    };
    Bad { kind, detail, retry_after: error.retry_after(), usage: None }
}

/// Classifies a collected answer: the reply of a good turn, or why it is bad.
///
/// # Errors
/// The answer is not a good turn.
pub fn classify(collected: Collected) -> Result<Reply, Bad> {
    match collected {
        Collected::Runaway(partial) => {
            Err(Bad { usage: partial.usage, ..Bad::new(BadKind::Runaway, "the answer ran past 256 KiB of text") })
        }
        Collected::Failed { error, partial } => {
            let mut bad = match &error {
                ProviderError::EmptyReply => Bad::new(BadKind::Empty, error.to_string()),
                ProviderError::Unavailable(_) => Bad::new(BadKind::Unavailable, error.to_string()),
                _ if error.is_model_limited() => {
                    Bad { retry_after: error.retry_after(), ..Bad::new(BadKind::ModelLimited, error.to_string()) }
                }
                _ if !partial.produced() && is_overflow(&error) => Bad::new(BadKind::Overflow, error.to_string()),
                // Asked the same again, it runs as long again. Seen live: 13 times an hour, 14 minutes each.
                _ if partial.arrived >= LONG_ANSWER => Bad::new(BadKind::LongLost, error.to_string()),
                _ if partial.produced() => Bad::new(BadKind::Dropped, error.to_string()),
                _ => Bad::new(BadKind::Failed, error.to_string()),
            };
            bad.usage = partial.usage;
            Err(bad)
        }
        Collected::Done(reply) => {
            let usage = reply.usage;
            let fail = |kind, detail: &str| Err(Bad { usage, ..Bad::new(kind, detail) });
            match reply.finish {
                Some(FinishReason::ContentFilter) => {
                    fail(BadKind::Filtered, "the provider's content filter stopped the answer")
                }
                Some(FinishReason::Length) => fail(BadKind::Truncated, "the answer hit the output token limit"),
                _ if reply.calls.iter().any(|c| c.name.is_empty()) => {
                    fail(BadKind::Dropped, "a tool call arrived without its name")
                }
                _ if !reply.calls.is_empty() => Ok(reply),
                _ if reply.text.trim().is_empty() => fail(BadKind::Empty, "no text and no tool call"),
                _ => fail(BadKind::Lazy, &format!("text without a tool call: {}", quoted(&reply.text))),
            }
        }
    }
}

/// The start of what a model wrote, on one line, so that whoever reads the record sees why it
/// called nothing.
fn quoted(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut start: String = line.chars().take(QUOTED).collect();
    if start.len() < line.len() {
        start.push('…');
    }
    format!("\"{start}\"")
}

/// Whether the provider refused the prompt for its length.
fn is_overflow(error: &ProviderError) -> bool {
    if error.status() == Some(413) {
        return true;
    }
    // Some servers answer 200 and put the refusal in the stream, often without a status.
    let (ProviderError::Status { status: 400, message, .. } | ProviderError::Api { status: None | Some(400), message }) =
        error
    else {
        return false;
    };
    let m = message.to_ascii_lowercase();
    m.contains("context")
        && (m.contains("length") || m.contains("too long") || m.contains("maximum") || m.contains("exceed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    fn events(items: Vec<Result<StreamEvent, ProviderError>>) -> EventStream {
        Box::pin(stream::iter(items))
    }

    fn text(t: &str) -> Result<StreamEvent, ProviderError> {
        Ok(StreamEvent::TextDelta { text: t.into() })
    }

    fn call(index: u32, id: &str, name: &str, args: &str) -> Vec<Result<StreamEvent, ProviderError>> {
        vec![
            Ok(StreamEvent::ToolCallStart { index, id: id.into(), name: name.into() }),
            Ok(StreamEvent::ToolCallArgsDelta { index, delta: args.into() }),
        ]
    }

    fn finish(reason: FinishReason) -> Result<StreamEvent, ProviderError> {
        Ok(StreamEvent::Finish { reason })
    }

    async fn run(items: Vec<Result<StreamEvent, ProviderError>>) -> Result<Reply, Bad> {
        classify(collect(events(items), |_| {}).await)
    }

    #[tokio::test]
    async fn every_event_is_seen_as_it_arrives() {
        let mut items = vec![Ok(StreamEvent::ReasoningDelta { text: "why".into() }), text("Reading.")];
        items.extend(call(0, "c1", "read", "{}"));
        items.push(finish(FinishReason::ToolCalls));
        let mut seen = Vec::new();
        let collected = collect(events(items.clone()), |e| seen.push(e.clone())).await;
        assert!(matches!(collected, Collected::Done(_)));
        assert_eq!(seen, items.into_iter().map(Result::unwrap).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_tool_call_is_a_good_turn() {
        let mut items = vec![text("Reading it.")];
        items.extend(call(0, "c1", "read", r#"{"path":"#));
        items.push(Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: r#""a.txt"}"#.into() }));
        items.extend(call(1, "c2", "list", "{}"));
        items.push(Ok(StreamEvent::Usage { usage: Usage { input_tokens: 9, ..Usage::default() } }));
        items.push(finish(FinishReason::ToolCalls));
        let reply = run(items).await.unwrap();
        assert_eq!(reply.text, "Reading it.");
        assert_eq!(reply.calls.len(), 2);
        assert_eq!(reply.calls[0].arguments, r#"{"path":"a.txt"}"#);
        assert_eq!(reply.usage.unwrap().input_tokens, 9);
    }

    #[tokio::test]
    async fn text_without_a_tool_call_is_lazy() {
        let bad = run(vec![text("I'm ready.\n\nShall I start?"), finish(FinishReason::Stop)]).await.unwrap_err();
        assert_eq!(bad.kind, BadKind::Lazy);
        assert_eq!(bad.detail, r#"text without a tool call: "I'm ready. Shall I start?""#);
        let bad = run(vec![text(&"é".repeat(5000)), finish(FinishReason::Stop)]).await.unwrap_err();
        assert!(bad.detail.ends_with("é…\"") && bad.detail.chars().count() < 240, "{}", bad.detail);
    }

    #[tokio::test]
    async fn nothing_at_all_is_empty() {
        let bad = run(vec![text("  "), finish(FinishReason::Stop)]).await.unwrap_err();
        assert_eq!(bad.kind, BadKind::Empty);
        let bad = run(vec![Err(ProviderError::EmptyReply)]).await.unwrap_err();
        assert_eq!(bad.kind, BadKind::Empty);
    }

    #[tokio::test]
    async fn a_stream_that_breaks_after_output_is_dropped_and_its_calls_never_run() {
        let mut items = call(0, "c1", "write", r#"{"path":"a","content":"x"#);
        items.push(Err(ProviderError::Transport("reset".into())));
        let bad = run(items).await.unwrap_err();
        assert_eq!(bad.kind, BadKind::Dropped);
        let bad = run(vec![text("half")]).await.unwrap_err();
        assert_eq!(bad.kind, BadKind::Dropped, "a stream that just stops is incomplete");
    }

    #[tokio::test]
    async fn a_long_answer_that_broke_off_is_told_from_a_short_one() {
        let thinks = |bytes: usize| Ok(StreamEvent::ReasoningDelta { text: "x".repeat(bytes) });
        let stalled = || Err(ProviderError::IdleTimeout(Duration::from_secs(360)));
        let bad = run(vec![thinks(LONG_ANSWER / 2), thinks(LONG_ANSWER / 2), stalled()]).await.unwrap_err();
        assert_eq!(bad.kind, BadKind::LongLost);
        assert!(bad.detail.contains("no data from the provider"), "{}", bad.detail);
        assert_eq!(run(vec![thinks(100), stalled()]).await.unwrap_err().kind, BadKind::Failed);
        assert_eq!(run(vec![text("So:"), stalled()]).await.unwrap_err().kind, BadKind::Dropped);
        let mut writes = call(0, "c1", "write", &"x".repeat(LONG_ANSWER));
        writes.push(stalled());
        assert_eq!(run(writes).await.unwrap_err().kind, BadKind::LongLost);
    }

    #[tokio::test]
    async fn filter_and_length_stops_are_bad_even_with_calls() {
        let mut items = call(0, "c1", "read", "{}");
        items.push(finish(FinishReason::ContentFilter));
        assert_eq!(run(items).await.unwrap_err().kind, BadKind::Filtered);
        let mut items = call(0, "c1", "write", r#"{"path":"a","content":"x"#);
        items.push(finish(FinishReason::Length));
        assert_eq!(run(items).await.unwrap_err().kind, BadKind::Truncated);
    }

    #[tokio::test]
    async fn a_runaway_answer_is_cut_off() {
        let big = "la ".repeat(MAX_REPLY_TEXT / 3 + 10);
        let bad = run(vec![text(&big), finish(FinishReason::Stop)]).await.unwrap_err();
        assert_eq!(bad.kind, BadKind::Runaway);
    }

    #[tokio::test]
    async fn a_model_limit_mid_stream_keeps_its_wait() {
        let e = ProviderError::ModelLimited {
            status: Some(429),
            message: "busy".into(),
            retry_after: Duration::from_secs(30),
        };
        let bad = run(vec![Err(e)]).await.unwrap_err();
        assert_eq!(bad.kind, BadKind::ModelLimited);
        assert_eq!(bad.retry_after, Some(Duration::from_secs(30)));
    }

    #[test]
    fn start_failures_are_told_apart() {
        let status =
            |status, message: &str| ProviderError::Status { status, message: message.into(), retry_after: None };
        assert_eq!(classify_start(&status(502, "bad gateway")).kind, BadKind::Failed);
        // A refused key, balance or model is route-unavailable: another pool/fallback route may work.
        assert_eq!(classify_start(&status(401, "bad key")).kind, BadKind::Unavailable);
        assert_eq!(classify_start(&status(404, "no such model")).kind, BadKind::Unavailable);
        assert_eq!(
            classify_start(&status(400, "This model's maximum context length is 50000 tokens")).kind,
            BadKind::Overflow
        );
        assert_eq!(classify_start(&status(413, "too large")).kind, BadKind::Overflow);
        let limited =
            ProviderError::ModelLimited { status: None, message: "x".into(), retry_after: Duration::from_secs(20) };
        assert_eq!(classify_start(&limited).kind, BadKind::ModelLimited);
        let spent = ProviderError::Unavailable("the deepseek budget for today is used up".into());
        assert_eq!(classify_start(&spent).kind, BadKind::Unavailable);
        // The server's failures, not refusals: compacting the conversation would not help.
        let in_stream = |message: &str| ProviderError::Api { status: None, message: message.into() };
        for error in [
            ProviderError::IdleTimeout(Duration::from_secs(120)),
            in_stream("Upstream error, please retry"),
            ProviderError::Decode("not JSON".into()),
        ] {
            assert_eq!(classify_start(&error).kind, BadKind::Failed, "{error}");
        }
        let too_long = in_stream("the maximum context length is 50000 tokens");
        assert_eq!(classify_start(&too_long).kind, BadKind::Overflow, "a refusal inside the stream still is one");
        assert_eq!(classify_start(&status(422, "bad tool schema")).kind, BadKind::Refused);
    }

    fn ceiling() -> Ceiling {
        let req = andaime_core::ChatRequest {
            model: "m".into(),
            system: "s".repeat(4000),
            messages: Vec::new(),
            tools: Vec::new(),
            max_tokens: Some(500),
            temperature: None,
            tool_choice: andaime_core::ToolChoice::Auto,
        };
        Ceiling::of(&req)
    }

    #[tokio::test]
    async fn tokens_read_from_the_cache_are_counted_once() {
        let counted = async |input_tokens, cache_read_tokens| {
            let usage = Usage { input_tokens, cache_read_tokens, ..Usage::default() };
            let mut items = call(0, "c1", "read", "{}");
            items.push(Ok(StreamEvent::Usage { usage }));
            items.push(finish(FinishReason::ToolCalls));
            collect(events(items), |_| {}).await.prompt_tokens()
        };
        // Measured: the same prompt three times, then once more without a word of the cache.
        assert_eq!(counted(54_233, 5_568).await, 54_233);
        assert_eq!(counted(54_233, 54_208).await, 54_233);
        assert_eq!(counted(50_445, 0).await, 50_445);
        assert_eq!(counted(900, 53_000).await, 53_900, "a provider that counts them apart");
    }

    #[tokio::test]
    async fn what_an_answer_was_billed_is_its_usage_or_its_ceiling() {
        let (ceiling, prompt) = (ceiling(), ceiling().prompt_tokens());
        assert!(prompt >= 4000, "every byte of the prompt counts, uncached");
        let reported = Usage { input_tokens: 9, output_tokens: 3, ..Usage::default() };
        let mut items = call(0, "c1", "read", "{}");
        items.push(Ok(StreamEvent::Usage { usage: reported }));
        items.push(finish(FinishReason::ToolCalls));
        assert_eq!(collect(events(items), |_| {}).await.billed(ceiling), Some(reported));
        // Finished without usage: the whole prompt, and every byte that arrived as a token.
        let mut items = vec![text("12345678"), Ok(StreamEvent::ReasoningDelta { text: "why".into() })];
        items.extend(call(0, "c1", "read", "{}"));
        items.push(finish(FinishReason::ToolCalls));
        let done = collect(events(items), |_| {}).await;
        let arrived = Arrived { bytes: 8 + 3 + (2 + 4 + 2), calls: 1, finished: true };
        assert_eq!(done.billed(ceiling), Some(ceiling.unreported(arrived)));
        // Cut short without usage: the server may have gone on to max_tokens.
        let mut items = vec![text("12345678")];
        items.push(Err(ProviderError::Transport("reset".into())));
        let dropped = collect(events(items), |_| {}).await.billed(ceiling).unwrap();
        assert_eq!(dropped, Usage { input_tokens: prompt, output_tokens: 500, ..Usage::default() });
        let cut = collect(events(vec![Err(ProviderError::Incomplete)]), |_| {}).await;
        assert_eq!(cut.billed(ceiling), Some(ceiling.most()));
        // An error with a client status after output: what arrived was billed.
        let late = vec![text("abc"), Err(ProviderError::Api { status: Some(429), message: "late".into() })];
        assert_eq!(collect(events(late), |_| {}).await.billed(ceiling), Some(ceiling.most()));
        // Refused before any output: not billed.
        let refused = vec![Err(ProviderError::Api { status: Some(429), message: "busy".into() })];
        assert_eq!(collect(events(refused), |_| {}).await.billed(ceiling), None);
    }

    #[tokio::test]
    async fn reasoning_past_the_kept_text_still_counts() {
        let long = "r".repeat(MAX_REPLY_TEXT);
        let items = vec![
            Ok(StreamEvent::ReasoningDelta { text: long.clone() }),
            Ok(StreamEvent::ReasoningDelta { text: long.clone() }),
            text("ok"),
            finish(FinishReason::Stop),
        ];
        let collected = collect(events(items), |_| {}).await;
        let Collected::Done(reply) = &collected else { panic!("{collected:?}") };
        assert_eq!(reply.reasoning.len(), MAX_REPLY_TEXT, "kept");
        assert_eq!(reply.arrived, 2 * MAX_REPLY_TEXT + 2, "counted");
        assert!(collected.billed(ceiling()).unwrap().output_tokens > 2 * MAX_REPLY_TEXT as u64);
        // A runaway is cut off here, not at the server: it may run on to max_tokens.
        let big = "la ".repeat(MAX_REPLY_TEXT / 3 + 10);
        let runaway = collect(events(vec![text(&big)]), |_| {}).await;
        assert!(matches!(runaway, Collected::Runaway(_)));
        assert!(runaway.billed(ceiling()).unwrap().output_tokens >= big.len() as u64);
    }
}
