//! What the live socket pushes, and a transcript that is read along.

use crate::rig::{PATIENCE, Rig, keys, sorted};
use andaime_controller::run::RunEvent;
use andaime_store::AgentState;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

// ---- the live socket ---------------------------------------------------------------------------

/// A WebSocket client just big enough for the panel's live socket: text frames only.
struct Live {
    s: TcpStream,
}

impl Live {
    async fn connect(rig: &Rig) -> Self {
        let mut s = TcpStream::connect(("127.0.0.1", rig.port)).await.unwrap();
        let req = format!(
            "GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             Authorization: Bearer {}\r\n\r\n",
            rig.port, rig.token
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        Self { s }
    }

    async fn send(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mask = [7u8, 1, 9, 3];
        let mut frame = vec![0x81];
        match u8::try_from(payload.len()) {
            Ok(n) if n < 126 => frame.push(0x80 | n),
            _ => {
                frame.push(0x80 | 126);
                frame.extend(u16::try_from(payload.len()).unwrap().to_be_bytes());
            }
        }
        frame.extend(mask);
        frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
        self.s.write_all(&frame).await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        loop {
            let op = self.s.read_u8().await.unwrap() & 0x0f;
            let len = match self.s.read_u8().await.unwrap() & 0x7f {
                126 => u64::from(self.s.read_u16().await.unwrap()),
                127 => self.s.read_u64().await.unwrap(),
                n => u64::from(n),
            };
            let mut payload = vec![0u8; usize::try_from(len).unwrap()];
            self.s.read_exact(&mut payload).await.unwrap();
            if op == 1 {
                return serde_json::from_slice(&payload).unwrap();
            }
        }
    }

    /// The next message of `kind` that passes `ok`.
    async fn until(&mut self, kind: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let wait = async {
            loop {
                let m = self.recv().await;
                if m["type"] == kind && ok(&m["data"]) {
                    return m["data"].clone();
                }
            }
        };
        tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {kind}"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_live_socket_pushes_the_watched_page_after_run_events() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut live = Live::connect(&rig).await;
    live.send(r#"{"type":"watch","page":"agents","detail":"builder-01"}"#).await;
    let page = live.until("agents", |_| true).await;
    assert_eq!(page["agents"][0]["state"], "tool");
    let detail = live.until("agent", |_| true).await;
    assert_eq!((&detail["id"], &detail["layers"].as_array().unwrap().len()), (&json!("builder-01"), &5));

    rig.store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    rig.events.send(RunEvent::Agent { id: "builder-01".into() }).unwrap();
    let page = live.until("agents", |d| d["agents"][0]["state"] == "thinking").await;
    assert_eq!(page["counts"]["thinking"], 1);

    live.send(r#"{"type":"watch","page":"tasks","detail":"T-002"}"#).await;
    let tasks = live.until("tasks", |_| true).await;
    assert_eq!(tasks["counts"]["total"], 3);
    let task = live.until("task", |_| true).await;
    assert_eq!(task["deps"], json!(["T-001"]));
    rig.store.set_task_priority("T-002", "path").await.unwrap();
    rig.events.send(RunEvent::Task { id: "T-002".into() }).unwrap();
    let task = live.until("task", |d| d["priority"] == "path").await;
    assert_eq!(task["id"], "T-002");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_run_a_watched_page_is_pushed_empty() {
    let rig = Rig::start(false).await;
    let mut live = Live::connect(&rig).await;
    live.send(r#"{"type":"watch","page":"tasks","detail":null}"#).await;
    let tasks = live.until("tasks", |_| true).await;
    assert_eq!((&tasks["tasks"], &tasks["counts"]["total"]), (&json!([]), &json!(0)));
    rig.stop().await;
}

const TRANSCRIPT: &[&str] = &[
    "agent",
    "role",
    "session",
    "kind",
    "task",
    "state",
    "doing",
    "mid_turn",
    "ended",
    "started_at",
    "skipped",
    "entries",
    "live",
];
const ENTRY: &[&str] =
    &["seq", "at", "role", "title", "folded", "text", "reasoning", "calls", "call_id", "tool", "pictures"];

fn seqs(v: &Value) -> Vec<i64> {
    v["entries"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect()
}

fn stored(m: &andaime_core::ChatMessage) -> String {
    serde_json::to_string(m).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_transcript_is_read_along_after_a_seq() {
    use andaime_core::{ChatMessage, ToolCall};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let s = &rig.store;
    let path = "/api/agents/builder-01/messages";
    let r = rig.http.get(format!("{}{path}", rig.base)).send().await.unwrap();
    assert_eq!(r.status(), 401, "it needs a sign-in");
    let (code, body) = rig.get("/api/agents/nobody/messages").await;
    assert_eq!((code, &body["error"]), (404, &json!("no such agent")));

    let before = rig.ok(path).await;
    assert_eq!(keys(&before), sorted(TRANSCRIPT));
    assert_eq!((&before["session"], &before["entries"], &before["kind"]), (&json!(0), &json!([]), &json!("")));

    let packet = stored(&ChatMessage::user_text("Task T-001: Checkout page"));
    let n = s.start_agent_session("builder-01", "task", Some("T-001"), &packet).await.unwrap();
    let call = ToolCall { id: "c1".into(), name: "shell".into(), arguments: r#"{"command":"cargo test"}"#.into() };
    let ask = ChatMessage::Assistant {
        reasoning: Some("tests first".into()),
        text: Some("x".repeat(40_000)),
        tool_calls: vec![call],
    };
    s.put_message("builder-01", n, 1, &stored(&ask), Some("qwen")).await.unwrap();
    let file = format!("{}.png", "a".repeat(64));
    let seen = andaime_core::Picture { file: Some(file.clone()), ..andaime_core::Picture::new("/", "image/png", "") };
    let result = ChatMessage::Tool { call_id: "c1".into(), content: "ok".into(), pictures: vec![seen] };
    s.put_message("builder-01", n, 2, &stored(&result), None).await.unwrap();

    let t = rig.ok(path).await;
    assert_eq!((&t["session"], &t["kind"], &t["task"]), (&json!(n), &json!("task"), &json!("T-001")));
    assert_eq!((&t["state"], &t["mid_turn"], &t["ended"]), (&json!("tool"), &json!(true), &json!("")));
    assert_eq!(seqs(&t), [-1, 0, 1, 2]);
    let e = &t["entries"];
    assert_eq!(keys(&e[0]), sorted(ENTRY));
    assert_eq!(
        (&e[0]["role"], &e[0]["title"], &e[0]["folded"]),
        (&json!("system"), &json!("System prompt"), &json!(true))
    );
    assert!(e[0]["text"].as_str().unwrap().contains("Build it well."), "the cluster's playbook is in it");
    assert_eq!((&e[1]["title"], &e[1]["text"]), (&json!("Task packet"), &json!("Task T-001: Checkout page")));
    assert_eq!((&e[2]["role"], &e[2]["reasoning"]), (&json!("assistant"), &json!("tests first")));
    assert_eq!(e[2]["calls"], json!([{"id": "c1", "name": "shell", "arguments": r#"{"command":"cargo test"}"#}]));
    let text = e[2]["text"].as_str().unwrap();
    assert!(text.len() <= 16 * 1024 + 64 && text.contains("KB cut"), "a long text is cut: {}", text.len());
    assert_eq!((&e[3]["role"], &e[3]["tool"], &e[3]["call_id"]), (&json!("tool"), &json!("shell"), &json!("c1")));
    assert_eq!(e[3]["pictures"], json!([{"file": file, "label": "/"}]));

    let later = rig.ok(&format!("{path}?session={n}&after=1")).await;
    assert_eq!(seqs(&later), [2], "only what came after, without the system prompt");
    assert_eq!(later["entries"][0]["tool"], "shell", "named from the request before `after`");
    assert!(rig.ok(&format!("{path}?session={n}&after=2")).await["entries"].as_array().unwrap().is_empty());
    assert_eq!(
        seqs(&rig.ok(&format!("{path}?session=99&after=1")).await),
        [-1, 0, 1, 2],
        "another session starts over"
    );

    for seq in 3..603u64 {
        s.put_message("builder-01", n, seq, &stored(&ChatMessage::user_text(format!("note {seq}"))), None)
            .await
            .unwrap();
    }
    let full = rig.ok(path).await;
    let got = seqs(&full);
    assert!(got.len() <= 500, "{} entries", got.len());
    assert_eq!((got.first(), got.get(1), got.last()), (Some(&-1), Some(&105), Some(&602)), "the newest, oldest first");
    assert_eq!(full["skipped"], 105);

    // The control agents' sessions read the same way.
    let review =
        s.start_agent_session("overseer", "review", None, &stored(&ChatMessage::user_text("Review"))).await.unwrap();
    s.put_message("overseer", review, 1, &stored(&ChatMessage::assistant_text("All good.")), Some("ds")).await.unwrap();
    let o = rig.ok("/api/agents/overseer/messages").await;
    assert_eq!((&o["role"], &o["kind"], &o["mid_turn"]), (&json!("Overseer"), &json!("review"), &json!(false)));
    assert_eq!(seqs(&o), [-1, 0, 1]);
    assert_eq!(o["entries"][2]["text"], "All good.");

    let demo = rig.ok("/api/agents/anyone/messages?demo=1").await;
    assert_eq!(keys(&demo), sorted(TRANSCRIPT));
    assert_eq!(demo["agent"], "anyone");
    assert!(seqs(&rig.ok("/api/agents/anyone/messages?demo=1&after=5").await).iter().all(|s| *s > 5));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_is_served_to_whoever_may_read_agents() {
    let rig = Rig::start(true).await;
    let data = tempfile::tempdir().unwrap();
    let (kept, gone) = (format!("{}.png", "a".repeat(64)), format!("{}.png", "b".repeat(64)));
    let bytes: &[u8] = b"\x89PNG\r\n\x1a\nrest";
    std::fs::create_dir(data.path().join("pictures")).unwrap();
    std::fs::write(data.path().join("pictures").join(&kept), bytes).unwrap();
    std::fs::write(data.path().join("owner.token"), "secret").unwrap();
    let url = |file: &str| format!("{}/api/pictures/{file}", rig.base);
    let get = |file: &str| rig.http.get(url(file)).bearer_auth(&rig.token).send();

    let r = rig.http.get(url(&kept)).send().await.unwrap();
    assert_eq!(r.status(), 401, "it needs a sign-in");
    assert_eq!(get(&kept).await.unwrap().status(), 404, "this controller keeps none yet");
    rig.ctx.hub.set_pictures(andaime_controller::pictures::Pictures::new(data.path()));

    let r = get(&kept).await.unwrap();
    assert_eq!(r.status(), 200);
    let header = |name: &str| r.headers()[name].to_str().unwrap().to_owned();
    assert_eq!(header("content-type"), "image/png");
    assert_eq!(header("x-content-type-options"), "nosniff");
    assert_eq!(header("cache-control"), "private, max-age=86400, immutable");
    assert_eq!(r.bytes().await.unwrap(), bytes);

    for name in [gone.as_str(), "..%2Fowner.token", "owner.token", "%2e%2e%2fowner.token"] {
        let r = get(name).await.unwrap();
        assert_eq!(r.status(), 404, "{name}");
        assert_eq!(r.headers()["cache-control"], "no-store", "{name}");
        assert!(!r.text().await.unwrap().contains("secret"));
    }
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_turn_in_flight_streams_into_the_transcript_until_it_is_stored() {
    use andaime_agent::{Journal, Streaming};
    use andaime_controller::run::journal::StoreJournal;
    use andaime_core::{ChatMessage, StreamEvent, ToolCall};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let s = &rig.store;
    let path = "/api/agents/builder-01/messages";
    let n = s
        .start_agent_session("builder-01", "task", Some("T-001"), &stored(&ChatMessage::user_text("Do it")))
        .await
        .unwrap();
    s.set_agent_activity("builder-01", AgentState::Thinking, "qwen").await.unwrap();
    assert_eq!(rig.ok(path).await["live"], Value::Null, "nothing in flight yet");

    let journal = StoreJournal::new(rig.ctx.clone(), "builder-01", n);
    journal.streaming(Streaming::Started);
    let live = rig.ok(path).await["live"].clone();
    assert_eq!((&live["reasoning"], &live["text"], &live["calls"]), (&json!(""), &json!(""), &json!([])));
    assert!(live["started_at"].as_i64().unwrap() > 0);
    for e in [
        StreamEvent::ReasoningDelta { text: "The test ".into() },
        StreamEvent::ReasoningDelta { text: "names it.".into() },
        StreamEvent::TextDelta { text: "Running the tests.".into() },
        StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "shell".into() },
        StreamEvent::ToolCallArgsDelta { index: 0, delta: r#"{"command":"car"#.into() },
    ] {
        journal.streaming(Streaming::Event(&e));
    }
    let live = rig.ok(&format!("{path}?session={n}&after=0")).await["live"].clone();
    assert_eq!((&live["reasoning"], &live["text"]), (&json!("The test names it."), &json!("Running the tests.")));
    assert_eq!(live["calls"], json!([{"id": "c1", "name": "shell", "arguments": r#"{"command":"car"#}]));
    assert_eq!(live["trimmed"], 0);

    s.set_agent_activity("builder-01", AgentState::Queued, "").await.unwrap();
    assert_eq!(rig.ok(path).await["live"], Value::Null, "only a thinking agent has a turn in flight");
    s.set_agent_activity("builder-01", AgentState::Thinking, "qwen").await.unwrap();

    let call = ToolCall { id: "c1".into(), name: "shell".into(), arguments: r#"{"command":"cargo test"}"#.into() };
    let answer = ChatMessage::Assistant {
        reasoning: Some("The test names it.".into()),
        text: Some("Running the tests.".into()),
        tool_calls: vec![call],
    };
    journal.message(1, &answer, Some("qwen")).await.unwrap();
    let t = rig.ok(&format!("{path}?session={n}&after=0")).await;
    assert_eq!(t["live"], Value::Null, "stored, the turn is an entry");
    assert_eq!((seqs(&t), &t["entries"][0]["reasoning"]), (vec![1], &json!("The test names it.")));

    journal.streaming(Streaming::Started);
    journal.streaming(Streaming::Event(&StreamEvent::TextDelta { text: "Shall I".into() }));
    assert_eq!(rig.ok(path).await["live"]["text"], "Shall I");
    journal.streaming(Streaming::Dropped);
    assert_eq!(rig.ok(path).await["live"], Value::Null, "a thrown-away answer goes");
    journal.streaming(Streaming::Started);
    assert!(rig.ok(path).await["live"].is_object());
    drop(journal);
    assert_eq!(rig.ok(path).await["live"], Value::Null, "a session that ends leaves nothing in flight");

    assert_eq!(rig.ok("/api/agents/anyone/messages?demo=1").await["live"], Value::Null);
    rig.stop().await;
}
