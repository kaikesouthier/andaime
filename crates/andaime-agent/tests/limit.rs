//! Sessions on a route that gives its model only the end of a long prompt: every request stays
//! within what is known to arrive, and the agent keeps what it works with.

// Helpers outside `#[test]` functions may fail loudly too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{
    Activity, Bad, BadKind, Breaker, BreakerConfig, Ctl, Ended, HostCall, HostResult, Journal, JournalError,
    LadderConfig, ModelRoute, PathRules, Priority, Resolution, Role, Routes, Saved, Scheduler, Session, Spec, Ticket,
    ToolHost,
};
use andaime_core::{
    ChatMessage, ChatRequest, ContentPart, FinishReason, Picture, StreamEvent, ToolSpec, Usage, UsageRole,
};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The calls of one answer: tool and arguments.
type Calls = Vec<(&'static str, Value)>;

/// What a model does next, by what it is shown.
type Model = Box<dyn FnMut(&ChatRequest) -> Calls + Send>;

/// A provider that counts, and gives its model, only the end of a prompt longer than `whole` bytes.
struct Cutting {
    whole: usize,
    model: Mutex<Model>,
    seen: Mutex<Vec<ChatRequest>>,
}

impl Cutting {
    fn new(model: impl FnMut(&ChatRequest) -> Calls + Send + 'static) -> Arc<Self> {
        Self::giving(LIMIT, model)
    }

    fn giving(whole: usize, model: impl FnMut(&ChatRequest) -> Calls + Send + 'static) -> Arc<Self> {
        Arc::new(Self { whole, model: Mutex::new(Box::new(model)), seen: Mutex::default() })
    }

    /// The requests of turns, without those for a summary.
    fn turns(&self) -> Vec<ChatRequest> {
        self.seen.lock().unwrap().iter().filter(|r| !r.tools.is_empty()).cloned().collect()
    }
}

#[async_trait]
impl Provider for Cutting {
    fn id(&self) -> &'static str {
        "driftwood"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let bytes = text_bytes(&req);
        let summary = req.tools.is_empty();
        self.seen.lock().unwrap().push(req.clone());
        let cut = bytes > self.whole;
        let mut events = Vec::new();
        if cut || summary {
            // A model that sees only the end comments on it.
            let text = if cut { "I have read the attached file.".to_owned() } else { summary_text() };
            events.push(Ok(StreamEvent::TextDelta { text }));
        } else {
            let calls = (self.model.lock().unwrap())(&req);
            let turn = self.seen.lock().unwrap().len();
            for (i, (name, args)) in calls.iter().enumerate() {
                let index = u32::try_from(i).unwrap();
                events.push(Ok(StreamEvent::ToolCallStart {
                    index,
                    id: format!("call-{turn}-{i}"),
                    name: (*name).into(),
                }));
                events.push(Ok(StreamEvent::ToolCallArgsDelta { index, delta: args.to_string() }));
            }
        }
        let input_tokens = u64::try_from(if cut { self.whole / 10 } else { bytes / 4 }).unwrap();
        events.push(Ok(StreamEvent::Usage { usage: Usage { input_tokens, output_tokens: 9, ..Usage::default() } }));
        let reason = if cut || summary { FinishReason::Stop } else { FinishReason::ToolCalls };
        events.push(Ok(StreamEvent::Finish { reason }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// A summary twice as long as it was asked for.
fn summary_text() -> String {
    format!(
        "## Goal\nBuild the pages.\n\n## Files\n{}\n## Left\nThe rest of them.",
        "- src/a.tsx: a page\n".repeat(450)
    )
}

/// Bytes of text in a request, as the session counts them.
fn text_bytes(req: &ChatRequest) -> usize {
    let tools: usize =
        req.tools.iter().map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len()).sum();
    let messages: usize = req
        .messages
        .iter()
        .map(|m| match m {
            ChatMessage::User { .. } => user_text(m).len(),
            ChatMessage::Assistant { text, tool_calls, .. } => {
                let calls: usize = tool_calls.iter().map(|c| c.id.len() + c.name.len() + c.arguments.len()).sum();
                text.as_ref().map_or(0, String::len) + calls
            }
            ChatMessage::Tool { call_id, content, .. } => call_id.len() + content.len(),
        })
        .sum();
    req.system.len() + tools + messages
}

fn user_text(message: &ChatMessage) -> String {
    let ChatMessage::User { content } = message else { return String::new() };
    let texts = content.iter().filter_map(|p| match p {
        ContentPart::Text { text } => Some(text.as_str()),
        _ => None,
    });
    texts.collect()
}

/// The worker's side: files as `read` shows them, and pages with pictures.
#[derive(Default)]
struct Workspace {
    /// Lines in a file, when it is not the usual 100.
    lines: HashMap<&'static str, usize>,
}

/// A file as `read` shows it, about 68 bytes a line.
fn numbered(path: &str, from: usize, to: usize) -> String {
    (from..=to).map(|n| format!("{n:>6}\t{path} line {n} {}\n", "x".repeat(40))).collect()
}

#[async_trait]
impl ToolHost for Workspace {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        let text = |key: &str| call.args[key].as_str().unwrap_or_default();
        let path = text("path");
        match call.name {
            "finish" => HostResult::ending("Handed in."),
            "read" => HostResult::ok(numbered(path, 1, self.lines.get(path).copied().unwrap_or(100))),
            "write" => HostResult::ok(format!("Created {path} ({} bytes).", text("content").len())),
            "edit" => HostResult::ok(format!("Edited {path}: 1 replacement at line 7.")),
            "look" => HostResult {
                images: [375, 768, 1440]
                    .map(|w| Picture::new(format!("{path} at {w} px, the whole page"), "image/jpeg", ""))
                    .to_vec(),
                ..HostResult::ok(format!("Looked at {path}: no problems."))
            },
            _ => HostResult::ok("y".repeat(1_500)),
        }
    }
}

#[derive(Default)]
struct Book {
    messages: Mutex<Vec<(u64, ChatMessage)>>,
    checkpoints: Mutex<Vec<String>>,
    bad: Mutex<Vec<BadKind>>,
}

#[async_trait]
impl Journal for Book {
    async fn message(&self, seq: u64, message: &ChatMessage, _model: Option<&str>) -> Result<(), JournalError> {
        self.messages.lock().unwrap().push((seq, message.clone()));
        Ok(())
    }

    async fn checkpoint(&self, _first_kept: u64, text: &str) -> Result<(), JournalError> {
        self.checkpoints.lock().unwrap().push(text.to_owned());
        Ok(())
    }

    async fn bad_turns(&self, bad: &[Bad], _resolution: Resolution) {
        self.bad.lock().unwrap().extend(bad.iter().map(|b| b.kind));
    }

    async fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    async fn activity(&self, _activity: Activity<'_>) {}
}

/// Runs a builder whose rules, tools and task take `fixed` bytes, on a route known to give its
/// model at most [`LIMIT`] bytes.
async fn run(provider: &Arc<Cutting>, fixed: usize, host: Workspace) -> (Ended, Arc<Book>) {
    let main = ModelRoute {
        provider: Arc::clone(provider) as Arc<dyn Provider>,
        model: "qwen".into(),
        scheduler: Scheduler::new("bulk", 4, Duration::from_secs(60)),
        breaker: Arc::new(Breaker::new("driftwood".to_owned(), BreakerConfig::default())),
        accepts_images: true,
        context_window: 1_000_000,
        max_tokens: 8_000,
    };
    assert!(main.breaker.reach().saw(118_000, 8_000));
    assert_eq!(main.breaker.reach().limit(), Some(LIMIT));
    let tools = ["read", "write", "edit", "shell", "look", "finish"].map(|name| ToolSpec {
        name: name.into(),
        description: String::new(),
        parameters: json!({}),
    });
    let spec = Spec {
        agent: "builder-07".into(),
        session: 1,
        role: Role::Builder,
        system: "r".repeat(fixed),
        tools: tools.to_vec(),
        parallel: ["read"].map(String::from).into_iter().collect(),
        rules: PathRules::new(None, &[]).unwrap(),
        ladder: LadderConfig::default(),
        compact_at_pct: 60,
        max_turns: 500,
        ticket: Ticket { agent: "builder-07".into(), what: "T-001".into(), priority: Priority::Normal, unblocks: 0 },
    };
    let book = Arc::new(Book::default());
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let journal = Arc::clone(&book) as Arc<dyn Journal>;
    let session = Session::new(spec, routes, Arc::new(host), journal, Saved::new("Build the pages."));
    let (_tx, mut rx) = mpsc::channel(1);
    (session.run(&mut rx, &Ctl::default()).await, book)
}

/// The most bytes a request on the route may have, as is known from the start.
const LIMIT: usize = 90_000;

fn read(path: &str) -> Calls {
    vec![("read", json!({"path": path}))]
}

/// Seen live: "sent=90327 given_tokens=13053 limit=90000", six times in a row. A long result was
/// cut so that the request had the limit exactly, and then the lines of the pictures came on top.
#[tokio::test(start_paused = true)]
async fn the_lines_of_pictures_count_when_a_request_is_kept_within_the_limit() {
    let script = vec![vec![("look", json!({"path": "/"}))], read("src/long.ts"), vec![("finish", json!({}))]];
    let mut script = script.into_iter();
    let provider = Cutting::new(move |_| script.next().expect("the script ran out"));
    let host = Workspace { lines: HashMap::from([("src/long.ts", 800)]) };
    let (ended, book) = run(&provider, 65_000, host).await;
    let sent: Vec<usize> = provider.turns().iter().map(text_bytes).collect();
    assert!(sent.iter().all(|bytes| *bytes <= LIMIT), "{sent:?}, {:?}", book.bad.lock().unwrap());
    assert_eq!(ended, Ended::Finished);
    assert_eq!(*book.bad.lock().unwrap(), [], "no turn is lost to a limit that is known");
    assert_eq!(sent.len(), 3, "and no request is sent twice");
}

/// Whether a request has the whole of a file.
fn shows(req: &ChatRequest, path: &str) -> bool {
    let (first, last) = (format!("{path} line 1 "), format!("{path} line 100 "));
    req.messages
        .iter()
        .any(|m| matches!(m, ChatMessage::Tool { content, .. } if content.contains(&first) && content.contains(&last)))
}

/// The provider gives less than the lowest limit there is. A retry would send the same again, so the
/// session compacts at once and goes on.
#[tokio::test(start_paused = true)]
async fn a_request_the_model_was_not_given_is_never_sent_again_as_it_is() {
    let mut turn = 0;
    let provider = Cutting::giving(50_000, move |_| {
        turn += 1;
        if turn > 12 { vec![("finish", json!({}))] } else { read(&format!("src/{turn}.ts")) }
    });
    let (ended, book) = run(&provider, 30_000, Workspace::default()).await;
    assert_eq!(ended, Ended::Finished);
    let bad = book.bad.lock().unwrap().clone();
    assert!((1..=6).contains(&bad.len()) && bad.iter().all(|kind| *kind == BadKind::Overflow), "{bad:?}");
    let sent = provider.turns();
    assert_eq!(sent.len(), 13 + bad.len(), "one shorter request answers each of them");
    assert!(sent.windows(2).all(|two| two[0].messages != two[1].messages));
}

/// An agent that builds a page a step, each from the shared types and the page's own file, and
/// changes each page four times. It reads a file again when it does not have it any more, as agents
/// do; that is what a short memory costs.
fn page_builder(steps: usize) -> impl FnMut(&ChatRequest) -> Calls {
    let mut step = 0;
    let mut done = 0;
    move |req| {
        if step == steps {
            return vec![("finish", json!({}))];
        }
        let page = format!("src/page-{}.tsx", step / 4);
        let missing: Vec<&str> = ["src/types.ts", &page].into_iter().filter(|path| !shows(req, path)).collect();
        if !missing.is_empty() {
            return missing.into_iter().map(|path| ("read", json!({"path": path}))).collect();
        }
        done += 1;
        match done % 4 {
            1 => vec![("edit", json!({"path": page, "old_string": "o".repeat(700), "new_string": "n".repeat(900)}))],
            2 => vec![("shell", json!({"command": format!("npm test -- {page} # {step}")}))],
            3 if step % 4 == 0 => {
                vec![("write", json!({"path": format!("tests/page-{step}.test.ts"), "content": "t\n".repeat(3_000)}))]
            }
            3 => vec![("look", json!({"path": format!("/page-{step}")}))],
            _ => {
                step += 1;
                vec![("shell", json!({"command": format!("git diff # {step}")}))]
            }
        }
    }
}

/// Its 160 turns of work took 1,206 turns with 1,055 reads and 59 summaries on rules of 65,000 bytes
/// (263 with 45 and 13 on 45,000, and 66 answers thrown away) while requests lost their oldest
/// results first and kept every file written.
#[tokio::test(start_paused = true)]
async fn an_agent_with_little_room_keeps_its_thread() {
    for (fixed, most_reads, most_summaries, most_new_starts) in [(65_000, 45, 10, 125), (45_000, 20, 2, 50)] {
        let provider = Cutting::new(page_builder(40));
        let (ended, book) = run(&provider, fixed, Workspace::default()).await;
        assert_eq!(ended, Ended::Finished);
        assert_eq!(*book.bad.lock().unwrap(), []);
        let seen = provider.seen.lock().unwrap().clone();
        let longest = seen.iter().map(text_bytes).max().unwrap();
        assert!((LIMIT - 2_000..=LIMIT).contains(&longest), "summaries too stay within the limit, and it is used");

        let turns = provider.turns();
        let reads = book.messages.lock().unwrap().iter().filter(|(_, m)| is_file(m)).count();
        let summaries = seen.len() - turns.len();
        let new_starts = turns.windows(2).filter(|t| !t[1].messages.starts_with(&t[0].messages)).count();
        let counts =
            format!("{fixed}: {reads} reads, {summaries} summaries, {new_starts} new starts of {}", turns.len());
        assert!(reads <= most_reads && summaries <= most_summaries && new_starts <= most_new_starts, "{counts}");

        for checkpoint in book.checkpoints.lock().unwrap().iter() {
            assert!(checkpoint.chars().count() <= 4_500, "{}", checkpoint.len());
            assert!(checkpoint.starts_with("## Goal\nBuild") && checkpoint.ends_with("## Left\nThe rest of them."));
        }
        // A file the agent worked on last is still there after a summary.
        for (_, next) in seen.iter().zip(seen.iter().skip(1)).filter(|(summary, _)| summary.tools.is_empty()) {
            assert!(next.messages.iter().any(is_file), "no file is left to work with");
        }
    }
}

/// Seen live: a builder that wanted to know eight files before its first change, with room for five,
/// read them in turn thirteen times. The summary that came at last had all it needed, and it began to
/// build. An agent that goes in circles gets that summary at once.
#[tokio::test(start_paused = true)]
async fn an_agent_that_reads_in_circles_is_given_a_summary() {
    let files: Vec<String> = (0..8).map(|n| format!("src/part-{n}.ts")).collect();
    let mut round = 0;
    let provider = Cutting::new(move |req| {
        // It begins once it has read all of them, or knows from its summary what is in them.
        if user_text(&req.messages[0]).contains("## Left") {
            return vec![("finish", json!({}))];
        }
        round += 1;
        assert!(round < 40, "it never gets out");
        files.iter().skip(round % 2 * 4).take(4).map(|path| ("read", json!({"path": path}))).collect()
    });
    let (ended, book) = run(&provider, 45_000, Workspace::default()).await;
    assert_eq!(ended, Ended::Finished);
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1);
    let turns = provider.turns();
    assert_eq!(turns.len(), 6, "the third time it read four of them was the last");
    let advice = "You have read this 3 times";
    let told = |req: &ChatRequest| format!("{:?}", req.messages).contains(advice);
    assert!(!turns[..5].iter().any(told), "before that it is left alone");
}

fn is_file(message: &ChatMessage) -> bool {
    matches!(message, ChatMessage::Tool { content, .. } if content.starts_with("     1\t"))
}

/// A model that sees its own earlier `write` with a note in place of the text may copy the note.
#[tokio::test(start_paused = true)]
async fn the_note_for_a_text_left_out_never_becomes_a_file() {
    let page = |content: String| vec![("write", json!({"path": "src/page.tsx", "content": content}))];
    let mut turn = 0;
    let provider = Cutting::new(move |req| {
        turn += 1;
        match turn {
            1 => page("p".repeat(20_000)),
            2 => read("src/types.ts"),
            3 => {
                let ChatMessage::Assistant { tool_calls, .. } = &req.messages[1] else { panic!("the first answer") };
                let seen: Value = serde_json::from_str(&tool_calls[0].arguments).unwrap();
                page(seen["content"].as_str().unwrap().to_owned())
            }
            _ => vec![("finish", json!({}))],
        }
    });
    let (ended, book) = run(&provider, 65_000, Workspace::default()).await;
    assert_eq!(ended, Ended::Finished);
    let messages = book.messages.lock().unwrap();
    let results: Vec<&str> = messages
        .iter()
        .filter_map(|(_, m)| match m {
            ChatMessage::Tool { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(results[0], "Created src/page.tsx (20000 bytes).");
    assert!(results[2].starts_with("Error: these arguments hold the machine's note"), "{}", results[2]);
}
