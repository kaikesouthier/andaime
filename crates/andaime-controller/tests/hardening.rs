//! Regression tests for the first audit of the controller: a real controller, and where a
//! finding needs one a real worker, over loopback. Each test states the safe behavior.
//!
//! Waits follow the hub's events under a generous timeout; nothing sleeps to wait.

// A test crate: its helpers fail by panicking, like the tests themselves.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{ExecCall, GateError, GateExec, HubExec};
use andaime_proto::{Capabilities, PROTOCOL_VERSION, WorkerMsg};
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(30);

fn config(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.validated().unwrap()
}

async fn start(dir: &Path) -> (Controller, CancellationToken) {
    let shutdown = CancellationToken::new();
    (andaime_controller::start(config(dir), Env::default(), shutdown.clone()).await.unwrap(), shutdown)
}

async fn stop(ctl: Controller, shutdown: &CancellationToken) {
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

/// Waits until `ok` holds, checking again after every hub event.
async fn until(hub: &Hub, what: &str, ok: impl AsyncFn(&Hub) -> bool) {
    let mut events = hub.subscribe();
    let wait = async {
        while !ok(hub).await {
            match events.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("the hub closed while waiting for {what}"),
            }
        }
    };
    tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

struct Panel {
    http: reqwest::Client,
    base: String,
    auth: String,
}

impl Panel {
    fn new(ctl: &Controller) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(ctl.ca_pem.as_bytes()).unwrap()])
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self {
            http,
            base: format!("https://127.0.0.1:{}", ctl.panel_addr.port()),
            auth: format!("Bearer {}", ctl.owner_token),
        }
    }

    async fn get(&self, path: &str) -> Value {
        let r = self.http.get(format!("{}{path}", self.base)).header("authorization", &self.auth).send().await.unwrap();
        assert!(r.status().is_success(), "GET {path}: {}", r.status());
        r.json().await.unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .header("authorization", &self.auth)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    async fn token(&self) -> String {
        let (_, t) = self.post("/api/tokens", json!({"uses": 1, "ttl_hours": 1})).await;
        t["token"].as_str().unwrap().to_owned()
    }
}

fn worker_config(ctl: &Controller, dir: &Path, name: &str, token: &str) -> andaime_worker::WorkerConfig {
    andaime_worker::WorkerConfig {
        controller: format!("127.0.0.1:{}", ctl.worker_addr.port()),
        token: Some(token.to_owned()),
        data_dir: dir.join(name).join("data"),
        workspace: dir.join(name).join("workspace"),
        name: name.to_owned(),
        labels: vec![],
        slots: 2,
        services_port: 0,
    }
}

fn tls_client(ctl: &Controller) -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(andaime_pki::cert_der_from_pem(&ctl.ca_pem).unwrap()).unwrap();
    let tls = rustls::ClientConfig::builder_with_provider(andaime_pki::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(tls))
}

/// Sends a raw WebSocket upgrade and returns the status line and the open stream.
async fn upgrade(
    ctl: &Controller,
    port: u16,
    name: &str,
    path: &str,
    extra: &str,
) -> Option<(String, tokio_rustls::client::TlsStream<tokio::net::TcpStream>)> {
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let mut s = tls_client(ctl).connect(ServerName::try_from(name.to_owned()).unwrap(), tcp).await.ok()?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{extra}\r\n"
    );
    s.write_all(req.as_bytes()).await.ok()?;
    let mut buf = vec![0u8; 1024];
    let n = tokio::time::timeout(PATIENCE, s.read(&mut buf)).await.ok()?.ok()?;
    let head = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or_default().to_owned();
    Some((head, s))
}

// ---- finding 4: drain survives a reconnect ------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_survives_a_reconnect_and_waiting_calls_run_after_undrain() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let token = panel.token().await;
    let worker = tokio::spawn(andaime_worker::run(worker_config(&ctl, dir.path(), "w", &token), shutdown.clone()));
    until(&ctl.hub, "online", async |h| h.live_workers().len() == 1).await;

    let (s, _) = panel.post("/api/workers/w-01/drain", json!({"on": true})).await;
    assert_eq!(s, 200);
    until(&ctl.hub, "drained", async |_| panel.get("/api/workers").await["enrolled"][0]["state"] == "drained").await;

    // The connection drops and comes back: the drain holds on both sides.
    ctl.hub.reap(Duration::ZERO);
    until(&ctl.hub, "the drop", async |h| h.live_workers().is_empty()).await;
    until(&ctl.hub, "the reconnect", async |h| h.live_workers().len() == 1).await;
    assert!(ctl.hub.live_workers()[0].draining, "the controller still knows it drains");
    until(&ctl.hub, "drained again", async |_| panel.get("/api/workers").await["enrolled"][0]["state"] == "drained")
        .await;

    // A call made now waits instead of vanishing...
    let (s, row) = panel.post("/api/workers/w-01/exec", json!({"tool": "list"})).await;
    assert_eq!(s, 202);
    let id = row["id"].as_str().unwrap().to_owned();
    assert_eq!(panel.get(&format!("/api/execs/{id}")).await["exec"]["state"], "queued");
    // ...and runs once the drain ends.
    let (s, _) = panel.post("/api/workers/w-01/drain", json!({"on": false})).await;
    assert_eq!(s, 200);
    let done = ctl.hub.wait_exec(&id, PATIENCE).await.unwrap().expect("the waiting call ran");
    assert_eq!(done.state, andaime_store::ExecState::Done);

    stop(ctl, &shutdown).await;
    tokio::time::timeout(PATIENCE, worker).await.unwrap().unwrap().unwrap();
}

/// The room of finished tasks is given back while a worker is paused, and nothing else runs there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draining_worker_still_clears_finished_tasks_away() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let token = panel.token().await;
    let worker = tokio::spawn(andaime_worker::run(worker_config(&ctl, dir.path(), "w", &token), shutdown.clone()));
    until(&ctl.hub, "online", async |h| h.live_workers().len() == 1).await;
    let (s, _) = panel.post("/api/workers/w-01/drain", json!({"on": true})).await;
    assert_eq!(s, 200);
    until(&ctl.hub, "drained", async |_| panel.get("/api/workers").await["enrolled"][0]["state"] == "drained").await;

    let gate = HubExec::new(Arc::clone(&ctl.hub));
    assert!(gate.workers().is_empty() && gate.tidied() == ["w-01"]);
    let call = |action: &str| ExecCall {
        worker: "w-01".into(),
        id: format!("tidy.test.{action}"),
        tool: "repo".into(),
        input: json!({"action": action, "min_age_secs": 0}),
        cwd: None,
        timeout: PATIENCE,
    };
    let kept = gate.exec(call("task_checkouts"), &shutdown).await.unwrap();
    assert!(!kept.is_error && kept.content.contains("agents"), "{kept:?}");
    let other = gate.exec(call("list_branches"), &shutdown).await;
    assert!(matches!(other, Err(GateError::WorkerGone(_))), "{other:?}");
    assert_eq!(panel.get("/api/workers").await["enrolled"][0]["state"], "drained", "it is still paused");

    // Nothing is removed from a worker whose faults are being looked into.
    for source in ["builder-01", "builder-02"] {
        ctl.hub.record_worker_fault("w-01", "checkout_corrupt", true, source, "no usable git directory").await;
    }
    assert!(gate.tidied().is_empty());

    stop(ctl, &shutdown).await;
    tokio::time::timeout(PATIENCE, worker).await.unwrap().unwrap().unwrap();
}

// ---- findings 11-13: revoked workers ------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_worker_gets_no_calls_and_its_open_calls_fail() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let token = panel.token().await;
    let wcfg = worker_config(&ctl, dir.path(), "w", &token);
    let ex = andaime_worker::executor::Executor::new(&wcfg.data_dir, &wcfg.workspace).unwrap();
    let id = andaime_worker::enroll(&wcfg, &token, &ex).await.unwrap().worker_id;
    drop(ex);

    // The worker is offline: the call waits.
    let (s, row) = panel.post(&format!("/api/workers/{id}/exec"), json!({"tool": "list"})).await;
    assert_eq!(s, 202);
    let exec_id = row["id"].as_str().unwrap().to_owned();
    let (s, _) = panel.post(&format!("/api/workers/{id}/revoke"), json!({})).await;
    assert_eq!(s, 200);
    let failed = panel.get(&format!("/api/execs/{exec_id}")).await["exec"].clone();
    assert_eq!(failed["state"], "failed");
    assert!(failed["output"]["content"].as_str().unwrap().contains("revoked"), "{failed}");
    let (s, body) = panel.post(&format!("/api/workers/{id}/exec"), json!({"tool": "list"})).await;
    assert_eq!(s, 400, "{body}");
    stop(ctl, &shutdown).await;
}

/// A worker that is still connected when the owner revokes it loses its connection and its
/// waiting call at once; nothing new is accepted or stored open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connected_revoked_worker_is_dropped_and_its_waiting_call_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let token = panel.token().await;
    let worker = tokio::spawn(andaime_worker::run(worker_config(&ctl, dir.path(), "w", &token), shutdown.clone()));
    until(&ctl.hub, "online", async |h| h.live_workers().len() == 1).await;
    let id = ctl.hub.live_workers()[0].id.clone();

    // While it drains, the call waits: the worker is connected but takes no work.
    let (s, _) = panel.post(&format!("/api/workers/{id}/drain"), json!({"on": true})).await;
    assert_eq!(s, 200);
    let (s, row) = panel.post(&format!("/api/workers/{id}/exec"), json!({"tool": "list"})).await;
    assert_eq!(s, 202);
    let exec_id = row["id"].as_str().unwrap().to_owned();
    assert_eq!(panel.get(&format!("/api/execs/{exec_id}")).await["exec"]["state"], "queued");

    let (s, _) = panel.post(&format!("/api/workers/{id}/revoke"), json!({})).await;
    assert_eq!(s, 200);
    let failed = panel.get(&format!("/api/execs/{exec_id}")).await["exec"].clone();
    assert_eq!(failed["state"], "failed");
    assert!(failed["output"]["content"].as_str().unwrap().contains("revoked"), "{failed}");
    assert!(ctl.hub.live_workers().is_empty(), "the connected worker is dropped");
    assert!(ctl.store.open_execs(&id).await.unwrap().is_empty());
    let (s, body) = panel.post(&format!("/api/workers/{id}/exec"), json!({"tool": "list"})).await;
    assert_eq!(s, 400, "{body}");
    assert!(body.to_string().contains("revoked"), "{body}");
    stop(ctl, &shutdown).await;
    tokio::time::timeout(PATIENCE, worker).await.unwrap().unwrap().unwrap();
}

/// `text` as one masked WebSocket frame, as a client sends it.
fn frame(text: &str) -> Vec<u8> {
    let mask = [7u8, 1, 9, 3];
    let mut out = vec![0x81];
    match u16::try_from(text.len()) {
        Ok(n) if n < 126 => out.push(0x80 | u8::try_from(n).unwrap()),
        Ok(n) => {
            out.push(0x80 | 126);
            out.extend(n.to_be_bytes());
        }
        Err(_) => {
            out.push(0x80 | 127);
            out.extend(u64::try_from(text.len()).unwrap().to_be_bytes());
        }
    }
    out.extend(mask);
    out.extend(text.bytes().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
    out
}

// ---- finding 2: a stalled WebSocket writer cannot hold its session forever ----------------------

/// A connected worker that stops reading cannot keep its session and connection place once the
/// hub drops it: the writer is cancelled instead of waiting on the peer forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_worker_writer_is_dropped_and_releases_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let token = panel.token().await;
    let wcfg = worker_config(&ctl, dir.path(), "stalled", &token);
    let ex = andaime_worker::executor::Executor::new(&wcfg.data_dir, &wcfg.workspace).unwrap();
    let who = andaime_worker::enroll(&wcfg, &token, &ex).await.unwrap();
    drop(ex);
    let id = who.worker_id.clone();

    // Connect as the enrolled worker, then stop reading after the upgrade.
    let port = ctl.worker_addr.port();
    let tcp = tokio::net::TcpSocket::new_v4().unwrap();
    tcp.set_recv_buffer_size(8 * 1024).unwrap();
    let tcp = tcp.connect(format!("127.0.0.1:{port}").parse().unwrap()).await.unwrap();
    let name = ServerName::try_from(andaime_pki::CONTROLLER_NAME).unwrap();
    let mut stream = tokio_rustls::TlsConnector::from(who.client_config().unwrap()).connect(name, tcp).await.unwrap();
    let ask = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        andaime_proto::CONTROL_PATH
    );
    stream.write_all(ask.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    assert!(head.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
    let hello = WorkerMsg::Hello {
        protocol: PROTOCOL_VERSION,
        version: "test".into(),
        name: "stalled".into(),
        capabilities: Capabilities { tools: vec!["list".into()], slots: 1, ..Capabilities::default() },
        running: vec![],
    };
    stream.write_all(&frame(&hello.to_json().unwrap())).await.unwrap();
    until(&ctl.hub, "the stalled worker online", async |h| h.live_workers().len() == 1).await;

    // Fill the outbound path with messages far larger than the peer's receive window: the
    // writer blocks inside the socket send because nothing reads on the other end.
    let padding = "x".repeat(1 << 20);
    for i in 0..4 {
        let new = andaime_store::NewExec {
            id: Some(format!("stall.{i}")),
            worker_id: id.clone(),
            tool: "list".into(),
            input: json!({"path": ".", "padding": padding}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "owner".into(),
        };
        ctl.hub.exec(new).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Reap drops the connection and cancels its writer; the session (and with it the
    // connection slot's Hold) must end promptly instead of hanging on the stalled send.
    ctl.hub.reap(Duration::ZERO);
    tokio::time::timeout(Duration::from_secs(5), ctl.hub.wait_sessions())
        .await
        .expect("a stalled writer must not hold its session after the connection is dropped");
    drop(stream);

    stop(ctl, &shutdown).await;
}

// ---- finding 5: the live socket checks the Origin -----------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_live_socket_refuses_other_sites() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let ok = panel
        .http
        .post(format!("{}/api/login", panel.base))
        .json(&json!({"token": ctl.owner_token}))
        .send()
        .await
        .unwrap();
    let cookie = ok.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let port = ctl.panel_addr.port();
    let status = async |extra: String| upgrade(&ctl, port, "127.0.0.1", "/api/live", &extra).await.unwrap().0;

    let evil = status(format!("Origin: https://evil.example\r\nCookie: {cookie}\r\n")).await;
    assert!(evil.contains("403"), "another site's page is refused: {evil}");
    let sibling = status(format!("Origin: https://127.0.0.1:{}\r\nCookie: {cookie}\r\n", port + 1)).await;
    assert!(sibling.contains("403"), "another port is another origin: {sibling}");
    let none = status(format!("Cookie: {cookie}\r\n")).await;
    assert!(none.contains("403"), "a cookie needs an Origin: {none}");
    let own = status(format!("Origin: https://127.0.0.1:{port}\r\nCookie: {cookie}\r\n")).await;
    assert!(own.contains("101"), "the panel's own page gets in: {own}");
    let bearer = status(format!("Authorization: Bearer {}\r\n", ctl.owner_token)).await;
    assert!(bearer.contains("101"), "a bearer client sends no Origin: {bearer}");
    stop(ctl, &shutdown).await;
}

// ---- finding 4 (panel audit): the panel port caps connections per address too -------------------

/// Opens a plain HTTP connection to the panel and asks for `/api/health`, returning the stream
/// when the response's status line arrived and `None` when the server closed it first.
async fn plain_probe(port: u16) -> Option<(String, tokio::net::TcpStream)> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let request = format!("GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n");
    if stream.write_all(request.as_bytes()).await.is_err() {
        return None;
    }
    let mut buf = vec![0u8; 256];
    let n = tokio::time::timeout(PATIENCE, stream.read(&mut buf)).await.ok()?.ok()?;
    if n == 0 {
        return None;
    }
    let head = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or_default().to_owned();
    Some((head, stream))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn panel_connections_are_capped_per_address_and_the_owner_gets_back_in() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let mut cfg = config(dir.path());
    cfg.controller.panel_tls = false;
    let ctl = andaime_controller::start(cfg, Env::default(), shutdown.clone()).await.unwrap();
    let port = ctl.panel_addr.port();
    let cap = andaime_controller::serve::AnonymousLimits::PANEL_PORT.per_address;

    let mut held = Vec::new();
    for _ in 0..cap + 8 {
        if let Some((head, stream)) = plain_probe(port).await {
            assert!(head.contains("200"), "{head}");
            held.push(stream);
        }
    }
    assert_eq!(held.len(), cap, "the panel keeps at most {cap} silent connections from one address");

    // The owner's own requests fail while the address is full; once the flood frees its places,
    // the owner's authenticated access works again.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let auth = format!("Bearer {}", ctl.owner_token);
    drop(held);
    let mut tries = 0;
    let response = loop {
        match http.get(format!("{base}/api/workers")).header("authorization", &auth).send().await {
            Ok(r) => break r,
            Err(_) if tries < 50 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("the owner after the flood: {e}"),
        }
    };
    assert_eq!(response.status(), 200, "the owner's bearer token gets in after the flood");
    stop(ctl, &shutdown).await;
}

// ---- finding 2: refused enrollments are bounded -------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn strangers_cannot_fill_the_events_with_refused_enrollments() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let enroll = async |i: usize, id: &str| {
        let token = format!("andaime1.{id}.not-the-secret.{}", ctl.ca_fingerprint);
        let cfg = worker_config(&ctl, dir.path(), &format!("anon{i}"), &token);
        let ex = andaime_worker::executor::Executor::new(&cfg.data_dir, &cfg.workspace).unwrap();
        andaime_worker::enroll(&cfg, &token, &ex).await.unwrap_err().to_string()
    };
    // An overlong id never reaches the controller: the worker refuses to parse it.
    let long = enroll(0, &"A".repeat(1 << 16)).await;
    assert!(long.contains("too long"), "{long}");
    let mut errors = Vec::new();
    for i in 1..=8 {
        errors.push(enroll(i, &format!("made-up-{i}")).await);
    }
    assert!(errors[..5].iter().all(|e| e.contains("not valid")), "{errors:?}");
    assert!(errors[5..].iter().all(|e| e.contains("too many failed enrollments")), "{errors:?}");
    let events = panel.get("/api/events").await;
    let refused: Vec<&Value> = events.as_array().unwrap().iter().filter(|e| e["kind"] == "enroll").collect();
    assert_eq!(refused.len(), 1, "one event per address and quiet period: {refused:?}");
    stop(ctl, &shutdown).await;
}

// ---- finding 3: connections without a certificate are capped, WebSockets included --------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anonymous_control_channels_are_capped_per_address() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let port = ctl.worker_addr.port();
    let mut held = Vec::new();
    for _ in 0..20 {
        if let Some((head, s)) = upgrade(&ctl, port, andaime_pki::CONTROLLER_NAME, "/v1/control", "").await
            && head.contains("101")
        {
            held.push(s);
        }
    }
    assert_eq!(held.len(), 8, "eight silent anonymous channels from one address, no more");
    // Their places come back when they close, and a real enrollment gets in.
    drop(held);
    let token = panel.token().await;
    let cfg = worker_config(&ctl, dir.path(), "legit", &token);
    let ex = andaime_worker::executor::Executor::new(&cfg.data_dir, &cfg.workspace).unwrap();
    let mut tries = 0;
    let id = loop {
        // The server notices the closed sockets as it reads them; give it a moment's events.
        match andaime_worker::enroll(&cfg, &token, &ex).await {
            Ok(id) => break id,
            Err(_) if tries < 50 => {
                tries += 1;
                settle(&ctl.hub).await;
            }
            Err(e) => panic!("enrollment after the flood: {e}"),
        }
    };
    assert_eq!(id.worker_id, "w-01");
    stop(ctl, &shutdown).await;
}

/// Waits for the next hub event or a short while, whichever is first.
async fn settle(hub: &Hub) {
    let mut events = hub.subscribe();
    let _ = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
}

// ---- finding 17 (panel audit): API answers are never cached --------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_answers_say_no_store_while_static_files_revalidate() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let api = panel
        .http
        .get(format!("{}/api/overview", panel.base))
        .header("authorization", &panel.auth)
        .send()
        .await
        .unwrap();
    assert_eq!(api.status(), 200);
    assert_eq!(api.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
    assert_eq!(api.headers().get("pragma").and_then(|v| v.to_str().ok()), Some("no-cache"));
    let health = panel.http.get(format!("{}/api/health", panel.base)).send().await.unwrap();
    assert_eq!(health.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
    let page = panel.http.get(format!("{}/", panel.base)).header("authorization", &panel.auth).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert_eq!(page.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-cache"));
    assert!(page.headers().get("pragma").is_none(), "static files keep their ETag revalidation");
    stop(ctl, &shutdown).await;
}

// ---- finding 7: strangers sharing the owner's address cannot lock the owner out ----------------

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_owner_signs_in_after_strangers_fail_from_the_same_address() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let mut tasks = Vec::new();
    for i in 0..50 {
        let (http, url) = (panel.http.clone(), format!("{}/api/login", panel.base));
        tasks.push(tokio::spawn(async move {
            http.post(url).json(&json!({"token": format!("wrong-{i}")})).send().await.unwrap().status().as_u16()
        }));
    }
    let mut checked = 0;
    for t in tasks {
        let status = t.await.unwrap();
        assert!(status == 401 || status == 429, "{status}");
        checked += usize::from(status == 401);
    }
    assert!(checked <= 5, "{checked} wrong tokens were checked; the budget is 5");
    let owner = panel
        .http
        .post(format!("{}/api/login", panel.base))
        .json(&json!({"token": ctl.owner_token}))
        .send()
        .await
        .unwrap();
    assert_eq!(owner.status(), 200, "the right token gets in");
    assert_eq!(panel.get("/api/health").await["ok"], true);
    assert!(panel.get("/api/workers").await["enrolled"].is_array(), "and so does the CLI's bearer token");
    stop(ctl, &shutdown).await;
}

// ---- finding 9: the cookie is Secure behind a proxy, and HSTS is sent --------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn behind_a_tls_proxy_the_session_cookie_is_secure() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let mut cfg = config(dir.path());
    cfg.controller.panel_tls = false;
    let ctl = andaime_controller::start(cfg, Env::default(), shutdown.clone()).await.unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let r = http
        .post(format!("http://127.0.0.1:{}/api/login", ctl.panel_addr.port()))
        .json(&json!({"token": ctl.owner_token}))
        .send()
        .await
        .unwrap();
    let set = r.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(set.contains("; Secure"), "attributes: {}", set.split_once(';').map(|(_, a)| a).unwrap_or_default());
    assert!(r.headers().contains_key("strict-transport-security"));
    stop(ctl, &shutdown).await;
}
