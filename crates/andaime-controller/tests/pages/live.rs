//! The live socket pushes the page that is watched.

use crate::rig::{PATIENCE, Rig};
use crate::schema::valid;
use crate::shapes::{fleet_schema, improve_schema, mesh_schema, network_schema, providers_schema, settings_schema};
use andaime_controller::run::RunEvent;
use andaime_store::{AgentState, NewAgent};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A WebSocket client just big enough for the panel's live socket: text frames, and packed ones.
struct Live {
    s: TcpStream,
    /// The kinds of the messages that came packed, in order.
    packed: Vec<String>,
}

impl Live {
    async fn connect(rig: &Rig, query: &str) -> Self {
        let mut s = TcpStream::connect(("127.0.0.1", rig.port)).await.unwrap();
        let req = format!(
            "GET /api/live{query} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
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
        Self { s, packed: Vec::new() }
    }

    async fn send(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mask = [7u8, 1, 9, 3];
        let mut frame = vec![0x81, 0x80 | u8::try_from(payload.len()).unwrap()];
        frame.extend(mask);
        frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
        self.s.write_all(&frame).await.unwrap();
    }

    async fn watch(&mut self, page: &str) {
        self.send(&format!(r#"{{"type":"watch","page":"{page}","detail":null}}"#)).await;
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
            if op == 1 || op == 2 {
                let mut text = String::new();
                let packs = op == 2;
                if packs {
                    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&payload[..]), &mut text).unwrap();
                } else {
                    text = String::from_utf8(payload).unwrap();
                }
                assert!(!text.contains("sk-t2"), "a live message leaks a secret: {text}");
                let message: Value = serde_json::from_str(&text).unwrap();
                if packs {
                    self.packed.push(message["type"].as_str().unwrap_or_default().to_owned());
                }
                return message;
            }
        }
    }

    /// The next message of `kind` that passes `ok`, and every message before it.
    async fn until(&mut self, kind: &str, ok: impl Fn(&Value) -> bool) -> (Value, Vec<Value>) {
        let wait = async {
            let mut before = Vec::new();
            loop {
                let m = self.recv().await;
                if m["type"] == kind && ok(&m["data"]) {
                    return (m["data"].clone(), before);
                }
                before.push(m);
            }
        };
        tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {kind}"))
    }
}

/// The Overview goes out every couple of seconds, and most of it is the same each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panel_that_can_unpack_gets_the_overview_once_and_then_its_changes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let turn = async |state| {
        rig.store.set_agent_activity("builder-02", state, "").await.unwrap();
        rig.events.send(RunEvent::Agent { id: "builder-02".into() }).unwrap();
    };
    let mut live = Live::connect(&rig, "?small=1").await;
    let (mut whole, _) = live.until("overview", |_| true).await;
    assert_eq!(live.packed.last().map(String::as_str), Some("overview"), "it is a long message");
    let parts = whole.as_object().unwrap().len();
    for state in [AgentState::Thinking, AgentState::Idle] {
        turn(state).await;
        let (changes, before) = live.until("overview_changes", |_| true).await;
        assert!(before.iter().all(|m| m["type"] != "overview"), "it goes out whole once");
        let changes = changes.as_object().unwrap().clone();
        assert!(changes.len() < parts / 2, "{:?}", changes.keys().collect::<Vec<_>>());
        whole.as_object_mut().unwrap().extend(changes);
    }
    let now = rig.ok("/api/overview").await;
    for part in ["project", "clusters", "mesh", "phases", "desk", "outcomes"] {
        assert_eq!(whole[part], now[part], "{part}");
    }

    let mut older = Live::connect(&rig, "").await;
    older.until("overview", |_| true).await;
    turn(AgentState::Thinking).await;
    older.until("overview", |_| true).await;
    assert_eq!(older.packed, Vec::<String>::new(), "one that did not say so gets text, and all of it each time");
    rig.stop().await;
}

/// A row from another version must not take the workers off the page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fleet_page_outlives_a_roll_out_it_cannot_read() {
    let rig = Rig::start(true).await;
    rig.store.set_meta("update.rollout.000001", r#"{"state": "from the future"}"#).await.unwrap();
    let mut live = Live::connect(&rig, "").await;
    live.watch("fleet").await;
    let (fleet, _) = live.until("fleet", |_| true).await;
    valid(&fleet, &fleet_schema());
    assert_eq!(fleet["updates"]["rollout"], Value::Null);
    assert_eq!(rig.ok("/api/updates").await["rollout"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_live_socket_pushes_the_watched_page_when_it_changes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut live = Live::connect(&rig, "").await;
    let mut other = Live::connect(&rig, "").await;
    other.watch("agents").await;
    other.until("agents", |_| true).await;

    live.watch("fleet").await;
    let (fleet, _) = live.until("fleet", |_| true).await;
    valid(&fleet, &fleet_schema());
    assert_eq!(fleet["tokens"], json!([]));
    rig.post("/api/tokens", json!({"label": "rack 3", "uses": 1, "ttl_hours": 1})).await;
    let (fleet, _) = live.until("fleet", |d| d["tokens"].as_array().is_some_and(|t| t.len() == 1)).await;
    assert_eq!(fleet["tokens"][0]["label"], "rack 3", "a token made is pushed without a new read");

    live.watch("providers").await;
    let (providers, _) = live.until("providers", |_| true).await;
    valid(&providers, &providers_schema());
    assert_eq!(providers["spend"][0]["state"], "normal");
    rig.cap();
    let (providers, _) = live.until("providers", |d| d["spend"][0]["state"] == "capped").await;
    assert_eq!(providers["roles"][2]["state"], "moved", "the master, after the overseer and the desk");

    let mut settings = Value::Null;
    for (page, schema) in
        [("network", network_schema()), ("improve", improve_schema()), ("settings", settings_schema())]
    {
        live.watch(page).await;
        let (data, _) = live.until(page, |_| true).await;
        valid(&data, &schema);
        settings = data;
    }
    assert_eq!(
        (&settings["budget"][0]["state"], &settings["tokens"][0]["label"]),
        (&json!("capped"), &json!("rack 3"))
    );

    live.watch("network").await;
    live.until("network", |_| true).await;
    let agent =
        NewAgent { id: "builder-03".into(), run_id: rig.run_id, cluster: "audit".into(), role: "auditor".into() };
    rig.store.upsert_agent(agent).await.unwrap();
    rig.events.send(RunEvent::Agent { id: "builder-03".into() }).unwrap();
    let (network, _) = live.until("network", |d| d["clusters"][2]["agents"] == 1).await;
    assert_eq!((&network["profiles"][2]["name"], &network["profiles"][2]["agents"]), (&json!("offline"), &json!(1)));

    // A socket that watches another page gets none of these.
    other.watch("tasks").await;
    let (_, before) = other.until("tasks", |_| true).await;
    let kinds: Vec<&str> = before.iter().filter_map(|m| m["type"].as_str()).collect();
    assert!(kinds.iter().all(|k| ["overview", "agents"].contains(k)), "{kinds:?}");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_overview_is_pushed_after_an_agent_changes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut live = Live::connect(&rig, "").await;
    live.until("overview", |_| true).await;
    rig.store.set_agent_activity("builder-02", AgentState::Thinking, "").await.unwrap();
    rig.events.send(RunEvent::Agent { id: "builder-02".into() }).unwrap();
    let thinking = |d: &Value| {
        d["mesh"]["agents"]
            .as_array()
            .is_some_and(|a| a.iter().any(|a| a["id"] == "builder-02" && a["state"] == "thinking"))
    };
    let (overview, _) = live.until("overview", thinking).await;
    valid(&overview["mesh"], &mesh_schema());
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_demo_socket_pushes_the_sample_run() {
    let rig = Rig::start(false).await;
    let mut live = Live::connect(&rig, "?demo=1").await;
    live.watch("providers").await;
    let (providers, _) = live.until("providers", |_| true).await;
    valid(&providers, &providers_schema());
    assert_eq!(providers["accounts"].as_array().unwrap().len(), 2);
    live.watch("fleet").await;
    let (fleet, _) = live.until("fleet", |_| true).await;
    valid(&fleet, &fleet_schema());
    assert_eq!(fleet["workers"]["live"].as_array().unwrap().len(), 8);
    rig.stop().await;
}
