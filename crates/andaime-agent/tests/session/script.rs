//! A pretend provider that answers from a script.

use andaime_core::{ChatRequest, FinishReason, StreamEvent, Usage};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

// ---- a scripted provider ------------------------------------------------------------------------

pub(super) enum Answer {
    /// Fails before the stream starts.
    Refuse(ProviderError),
    /// Streams these events.
    Stream(Vec<Result<StreamEvent, ProviderError>>),
    /// Starts a stream that never sends anything.
    Hang,
    /// Streams these events, then nothing more, without ending.
    Partial(Vec<Result<StreamEvent, ProviderError>>),
    /// Never answers: the request stays out on the wire.
    Stall,
}

pub(super) struct Script {
    id: String,
    answers: Mutex<VecDeque<Answer>>,
    seen: Mutex<Vec<ChatRequest>>,
    /// Whether this stands for a provider that passes assistant reasoning back with tools.
    replays_reasoning: bool,
}

impl Script {
    pub(super) fn new(id: &str, answers: Vec<Answer>) -> Arc<Self> {
        Self::building(id, answers, false)
    }

    /// A provider whose client passes assistant reasoning back when tools are offered.
    pub(super) fn replays(id: &str, answers: Vec<Answer>) -> Arc<Self> {
        Self::building(id, answers, true)
    }

    fn building(id: &str, answers: Vec<Answer>, replays_reasoning: bool) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            answers: Mutex::new(answers.into()),
            seen: Mutex::new(Vec::new()),
            replays_reasoning,
        })
    }

    pub(super) fn seen(&self) -> Vec<ChatRequest> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        &self.id
    }

    fn sends_reasoning(&self) -> bool {
        self.replays_reasoning
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.seen.lock().unwrap().push(req);
        let answer = self.answers.lock().unwrap().pop_front();
        match answer {
            Some(Answer::Refuse(e)) => Err(e),
            Some(Answer::Stream(events)) => Ok(Box::pin(futures::stream::iter(events))),
            Some(Answer::Hang) => Ok(Box::pin(futures::stream::pending())),
            Some(Answer::Partial(events)) => {
                Ok(Box::pin(futures::StreamExt::chain(futures::stream::iter(events), futures::stream::pending())))
            }
            Some(Answer::Stall) => futures::future::pending().await,
            None => panic!("the script of {} ran out", self.id),
        }
    }
}

pub(super) fn call(id: &str, name: &str, args: Value) -> Vec<Result<StreamEvent, ProviderError>> {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

pub(super) fn calls(list: &[(&str, &str, Value)]) -> Answer {
    let mut events = Vec::new();
    for (i, (id, name, args)) in list.iter().enumerate() {
        let index = u32::try_from(i).unwrap();
        events.push(Ok(StreamEvent::ToolCallStart { index, id: (*id).into(), name: (*name).into() }));
        events.push(Ok(StreamEvent::ToolCallArgsDelta { index, delta: args.to_string() }));
    }
    events.push(Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }));
    Answer::Stream(events)
}

pub(super) fn one(id: &str, name: &str, args: Value) -> Answer {
    Answer::Stream(call(id, name, args))
}

pub(super) fn finish(id: &str) -> Answer {
    one(id, "finish", json!({"summary": "done"}))
}

pub(super) fn lazy() -> Answer {
    Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "I'm ready. Shall I start?".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ])
}

pub(super) fn dropped_mid_call() -> Answer {
    Answer::Stream(vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: "half".into(), name: "write".into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: r#"{"path":"a.py","content":"pri"#.into() }),
        Err(ProviderError::Transport("connection reset".into())),
    ])
}
