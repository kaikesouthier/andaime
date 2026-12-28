//! What the fake has served: requests by outcome, fault and rule, and the most recent ones.

use crate::script::FaultKind;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// Recent requests kept for [`Stats::recent`].
const RECENT: usize = 100;

/// How a chat-completions request was answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// A rule's answer, as scripted.
    Ok,
    /// No rule matched: the fallback answer.
    Fallback,
    /// 401: no key, or the wrong one.
    Unauthorized,
    /// 400: the body is not a chat-completions request.
    BadRequest,
    /// 413: the body is over the server's limit.
    TooLarge,
    /// 404: the script lists its models and this is not one.
    UnknownModel,
    /// 429: too many requests in flight (`concurrency_limit_exceeded`).
    Busy,
    /// 429: over the script's start limit.
    StartLimited,
    /// 429 from a `rate_limit` fault.
    RateLimited,
    /// 429 from a `model_limit` fault.
    ModelLimited,
    /// An `http_error` fault.
    HttpError,
    /// The answer has no text and no tool call.
    Empty,
    /// Text without a tool call, from a `lazy` fault.
    Lazy,
    /// The connection is cut mid-answer.
    Dropped,
    /// The answer finished `length` (a `length` fault, or the request's `max_tokens`).
    Length,
    /// The answer finished `content_filter`.
    ContentFilter,
    /// The tool calls' arguments are not JSON.
    MalformedArgs,
    /// A tool call names an invented absolute path.
    AbsolutePath,
}

impl Outcome {
    /// The name used in stats and logs.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Fallback => "fallback",
            Self::Unauthorized => "unauthorized",
            Self::BadRequest => "bad_request",
            Self::TooLarge => "too_large",
            Self::UnknownModel => "unknown_model",
            Self::Busy => "busy",
            Self::StartLimited => "start_limited",
            Self::RateLimited => "rate_limited",
            Self::ModelLimited => "model_limited",
            Self::HttpError => "http_error",
            Self::Empty => "empty",
            Self::Lazy => "lazy",
            Self::Dropped => "dropped",
            Self::Length => "length",
            Self::ContentFilter => "content_filter",
            Self::MalformedArgs => "malformed_args",
            Self::AbsolutePath => "absolute_path",
        }
    }

    /// An agent would keep the turn: the rule's cursor moves on.
    pub(crate) fn is_good_turn(self) -> bool {
        matches!(self, Self::Ok | Self::Fallback | Self::MalformedArgs | Self::AbsolutePath)
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// One request, for [`Stats::recent`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Served {
    /// The server's request number, from 1.
    pub request: u64,
    pub model: String,
    /// The rule that answered; `None` for the fallback and for requests refused before any
    /// rule was matched.
    pub rule: Option<String>,
    pub outcome: Outcome,
    /// The faults that fired.
    pub faults: Vec<FaultKind>,
    pub stream: bool,
}

/// `GET /fake/stats`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    /// Chat-completions requests received.
    pub requests: u64,
    /// Requests being answered now.
    pub in_flight: u32,
    pub outcomes: BTreeMap<Outcome, u64>,
    pub faults: BTreeMap<FaultKind, u64>,
    /// Requests each rule answered; the fallback is `""`.
    pub rules: BTreeMap<String, u64>,
    /// The last 100 requests, oldest first.
    pub recent: Vec<Served>,
}

impl Stats {
    /// Requests with `outcome`.
    #[must_use]
    pub fn count(&self, outcome: Outcome) -> u64 {
        self.outcomes.get(&outcome).copied().unwrap_or(0)
    }
}

/// The counters behind [`Stats`].
#[derive(Debug, Default)]
pub(crate) struct Recorder {
    requests: u64,
    outcomes: BTreeMap<Outcome, u64>,
    faults: BTreeMap<FaultKind, u64>,
    rules: BTreeMap<String, u64>,
    recent: VecDeque<Served>,
}

impl Recorder {
    /// The next request's number.
    pub(crate) fn next_request(&mut self) -> u64 {
        self.requests += 1;
        self.requests
    }

    pub(crate) fn record(&mut self, served: Served) {
        tracing::info!(
            target: "andaime_fake",
            request = served.request,
            model = %served.model,
            rule = served.rule.as_deref().unwrap_or("-"),
            outcome = %served.outcome,
            faults = ?served.faults.iter().map(|f| f.name()).collect::<Vec<_>>(),
            stream = served.stream,
            "chat completion"
        );
        *self.outcomes.entry(served.outcome).or_default() += 1;
        for fault in &served.faults {
            *self.faults.entry(*fault).or_default() += 1;
        }
        let answered = !matches!(
            served.outcome,
            Outcome::Unauthorized
                | Outcome::BadRequest
                | Outcome::TooLarge
                | Outcome::UnknownModel
                | Outcome::Busy
                | Outcome::StartLimited
        );
        if answered {
            *self.rules.entry(served.rule.clone().unwrap_or_default()).or_default() += 1;
        }
        if self.recent.len() == RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(served);
    }

    pub(crate) fn snapshot(&self, in_flight: u32) -> Stats {
        Stats {
            requests: self.requests,
            in_flight,
            outcomes: self.outcomes.clone(),
            faults: self.faults.clone(),
            rules: self.rules.clone(),
            recent: self.recent.iter().cloned().collect(),
        }
    }
}
