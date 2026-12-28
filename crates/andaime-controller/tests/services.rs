//! Services with a hidden key, from a command's side to the service and back: a real controller,
//! a worker's real relay between them, and two services that stand in for the ones this was made
//! for. A data API of which one question may be asked, with its key from the environment; and a
//! Proxmox with a certificate of its own, its key from a file, and places. Both repeat every
//! header they are sent, so a key that could come back would.
//!
//! The worker's session is scripted, over the real channel, so the tests hold the call open and
//! play its command: what they have is what a sandbox has. The whole way with a worker that runs a
//! real command needs its `shell`, so it needs Unix; the last test says so elsewhere.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr, clippy::indexing_slicing)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_core::ToolOutput;
use andaime_pki::WorkerIdentity;
use andaime_proto::{Capabilities, ControllerMsg, PROTOCOL_VERSION, ServiceAccess, WorkerMsg};
use andaime_store::NewExec;
use andaime_worker::services::Relay;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(40);
const CENSUS_KEY: &str = "cen_live_7d1c5ecre7a94be0";
const PVE_SECRET: &str = "5ecre7aa-0b1c-4d2e-9f3e-77aa88bb99cc";
/// What the services answer to a long question.
const LONG: usize = 24 << 20;

// ---- the services ------------------------------------------------------------------------------------

/// What a service was asked: the request line, the headers and how long the body was.
#[derive(Clone, Default)]
struct Asked(Arc<Mutex<Vec<(String, HeaderMap, usize)>>>);

impl Asked {
    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().map(|(line, ..)| line.clone()).collect()
    }

    fn last(&self) -> (String, HeaderMap, usize) {
        self.0.lock().unwrap().last().unwrap().clone()
    }
}

async fn stand_in(State(asked): State<Asked>, request: Request) -> Response {
    let (head, body) = request.into_parts();
    let mut length = 0;
    let mut pieces = body.into_data_stream();
    while let Some(piece) = pieces.next().await {
        length += piece.unwrap().len();
    }
    let target = head.uri.path_and_query().map_or_else(String::new, ToString::to_string);
    asked.0.lock().unwrap().push((format!("{} {target}", head.method), head.headers.clone(), length));
    if head.uri.path().ends_with("/long") {
        let piece = Bytes::from(vec![b'l'; 1 << 20]);
        let pieces = (0..LONG >> 20).map(move |_| Ok::<_, std::io::Error>(piece.clone()));
        return Body::from_stream(futures::stream::iter(pieces)).into_response();
    }
    let sent: HashMap<String, String> = head
        .headers
        .iter()
        .map(|(name, value)| (name.to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
        .collect();
    let all = format!("{:?}", head.headers.values().map(|v| String::from_utf8_lossy(v.as_bytes())).collect::<Vec<_>>());
    let mut response = (StatusCode::OK, json!({"count": 42, "sent": sent}).to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert(header::LINK, all.parse().unwrap());
    headers.insert("x-account", all.parse().unwrap());
    response
}

/// A service on loopback; with `tls`, over TLS with a certificate no authority signed: its address
/// and the certificate's fingerprint.
async fn service(tls: bool) -> (String, String, Asked) {
    let asked = Asked::default();
    let app = Router::new().fallback(stand_in).with_state(asked.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    if !tls {
        tokio::spawn(async move { axum::serve(listener, app).await });
        return (format!("http://{addr}"), String::new(), asked);
    }
    let made = rcgen::generate_simple_self_signed(["pve.invalid".to_owned()]).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let config = rustls::ServerConfig::builder_with_provider(andaime_pki::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key.into())
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, app) = (acceptor.clone(), app.clone());
            tokio::spawn(async move {
                let Ok(stream) = acceptor.accept(tcp).await else { return };
                let app = hyper_util::service::TowerToHyperService::new(app);
                let http = hyper::server::conn::http1::Builder::new();
                let _ = http.serve_connection(hyper_util::rt::TokioIo::new(stream), app).await;
            });
        }
    });
    (format!("https://{addr}"), andaime_pki::fingerprint(made.cert.der()), asked)
}

// ---- the log -----------------------------------------------------------------------------------------

/// All that this process logs, on every thread.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn log() -> &'static Log {
    static LOG: OnceLock<Log> = OnceLock::new();
    LOG.get_or_init(|| {
        let log = Log::default();
        let writer = log.clone();
        // The WebSocket library writes whole messages at `trace`, which nobody turns on for it.
        let filter = tracing_subscriber::EnvFilter::new("trace,tungstenite=debug,tokio_tungstenite=debug");
        let subscriber = tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false);
        let _ = subscriber.with_writer(move || writer.clone()).try_init();
        log
    })
}

// ---- the controller and the worker ---------------------------------------------------------------------

struct World {
    dir: tempfile::TempDir,
    ctl: Controller,
    stop: CancellationToken,
    census: Asked,
    proxmox: Asked,
}

/// Both services as an owner would name them, with the addresses of those that stand in.
fn config(dir: &Path, census: &str, proxmox: &str, print: &str) -> Config {
    let header = dir.join("bookshop-proxmox.header");
    std::fs::write(&header, format!("Authorization: PVEAPIToken=tester@pve!andaime={PVE_SECRET}\n")).unwrap();
    let text = format!(
        r#"
        [services.census]
        url = "{census}"
        projects = ["fieldwork"]
        env = "CENSUS_URL"
        about = "Counts of companies."
        header = "X-API-Key"
        key_env = "CENSUS_API_KEY"
        allow = ["GET /api/v1/count"]
        at_once = 2
        per_day = 3

        [services.proxmox]
        url = "{proxmox}"
        projects = ["bookshop", "second"]
        env = "PROXMOX_URL"
        about = "A real Proxmox for tests."
        header_file = '{}'
        cert_sha256 = "{print}"
        allow = ["GET /api2/json/**", "* /api2/json/nodes/*/qemu/**", "POST /api2/json/nodes/*/storage/*/upload"]
        max_body_kb = 65536
        [[services.proxmox.places]]
        ids = "9100-9119"
        "#,
        header.display()
    );
    let mut cfg = Config::parse(&text).unwrap();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    // The scripted worker sends no heartbeat.
    cfg.controller.offline_after_secs = 600;
    cfg.validated().unwrap()
}

impl World {
    async fn start() -> Self {
        log();
        let dir = tempfile::tempdir().unwrap();
        let (census_url, _, census) = service(false).await;
        let (proxmox_url, print, proxmox) = service(true).await;
        let cfg = config(dir.path(), &census_url, &proxmox_url, &print);
        let env = Env::new(HashMap::from([("CENSUS_API_KEY".to_owned(), CENSUS_KEY.to_owned())]));
        let stop = CancellationToken::new();
        let ctl = andaime_controller::start(cfg, env, stop.clone()).await.unwrap();
        Self { dir, ctl, stop, census, proxmox }
    }

    /// The settings of a worker `name`, with a token to enroll with.
    async fn worker(&self, name: &str) -> andaime_worker::WorkerConfig {
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(self.ctl.ca_pem.as_bytes()).unwrap()])
            .build()
            .unwrap();
        let asked = http
            .post(format!("https://127.0.0.1:{}/api/tokens", self.ctl.panel_addr.port()))
            .bearer_auth(&self.ctl.owner_token)
            .json(&json!({"uses": 1, "ttl_hours": 1}));
        let answer: Value = asked.send().await.unwrap().json().await.unwrap();
        andaime_worker::WorkerConfig {
            controller: format!("127.0.0.1:{}", self.ctl.worker_addr.port()),
            token: Some(answer["token"].as_str().unwrap().to_owned()),
            data_dir: self.dir.path().join(name).join("data"),
            workspace: self.dir.path().join(name).join("workspace"),
            name: name.to_owned(),
            labels: vec![],
            slots: 4,
            services_port: 0,
        }
    }

    async fn enroll(&self, name: &str) -> WorkerIdentity {
        let cfg = self.worker(name).await;
        let executor = andaime_worker::executor::Executor::new(&cfg.data_dir, &cfg.workspace).unwrap();
        andaime_worker::enroll(&cfg, cfg.token.as_deref().unwrap(), &executor).await.unwrap()
    }

    /// Starts a command of `project`, as an agent or the gate does.
    async fn command(&self, project: &str, worker: &str, id: &str, command: &str) {
        let run = self.ctl.store.current_run(project).await.unwrap().id;
        let new = NewExec {
            id: Some(id.to_owned()),
            worker_id: worker.to_owned(),
            tool: "shell".into(),
            input: json!({"command": command}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "builder-01".into(),
        };
        self.ctl.hub.exec_of(Some(run), new, None).await.unwrap();
    }

    /// Stops the controller, then looks through all that it and the workers wrote and logged for
    /// the keys and `tokens`.
    async fn nothing_leaked(self, tokens: &[&str]) {
        self.stop.cancel();
        tokio::time::timeout(PATIENCE, self.ctl.join()).await.expect("the controller stops");
        let mut dirs: Vec<PathBuf> = vec![self.dir.path().to_owned()];
        let mut looked = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if !path.ends_with("bookshop-proxmox.header") {
                    let bytes = std::fs::read(&path).unwrap();
                    looked += 1;
                    for secret in [CENSUS_KEY, PVE_SECRET].iter().chain(tokens) {
                        assert!(!holds(&bytes, secret), "{secret} is in {}", path.display());
                    }
                }
            }
        }
        assert!(looked >= 5, "the store, the keys and the certificates: {looked}");
        let logged = log().0.lock().unwrap().clone();
        assert!(holds(&logged, "relaying services"), "this sees what is logged");
        for secret in [CENSUS_KEY, PVE_SECRET].iter().chain(tokens) {
            assert!(!holds(&logged, secret), "{secret} is in the log");
        }
    }
}

fn holds(all: &[u8], what: &str) -> bool {
    all.windows(what.len()).any(|w| w == what.as_bytes())
}

/// A scripted worker: its session, what it was sent, and its relay.
struct Worker {
    say: mpsc::UnboundedSender<WorkerMsg>,
    /// Every message as it came over the wire.
    heard: mpsc::UnboundedReceiver<String>,
    relay: Arc<Relay>,
    base: String,
}

impl Worker {
    /// Connects as `who`, with a relay unless it is `old`.
    async fn open(w: &World, who: &WorkerIdentity, old: bool) -> Self {
        let port = w.ctl.worker_addr.port();
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let name = ServerName::try_from(andaime_pki::CONTROLLER_NAME).unwrap();
        let tls = who.client_config().unwrap();
        let mut stream = tokio_rustls::TlsConnector::from(Arc::clone(&tls)).connect(name, tcp).await.unwrap();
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
        let capabilities =
            Capabilities { tools: vec!["shell".into()], slots: 4, services: true, ..Capabilities::default() };
        let hello = WorkerMsg::Hello {
            protocol: PROTOCOL_VERSION,
            version: "test".into(),
            name: "scripted".into(),
            capabilities,
            running: vec![],
        };
        let mut hello: Value = serde_json::from_str(&hello.to_json().unwrap()).unwrap();
        if old {
            // A worker from before this says nothing of it.
            hello["capabilities"].as_object_mut().unwrap().remove("services").unwrap();
        }
        let (mut read, mut write) = tokio::io::split(stream);
        write.write_all(&frame(&hello.to_string())).await.unwrap();
        let (say, mut said) = mpsc::unbounded_channel::<WorkerMsg>();
        tokio::spawn(async move {
            while let Some(msg) = said.recv().await {
                if write.write_all(&frame(&msg.to_json().unwrap())).await.is_err() {
                    return;
                }
            }
        });
        let (tell, heard) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(text) = next_text(&mut read).await {
                if tell.send(text).is_err() {
                    return;
                }
            }
        });
        // It has no mirror to keep anything for: nobody asks for a package.
        let relay = Relay::new(&format!("127.0.0.1:{port}"), 0, std::path::Path::new("unused"));
        relay.welcomed(tls);
        let base = relay.on_loopback().await.unwrap();
        Self { say, heard, relay, base }
    }

    /// The call `id` as it came over the wire, and what it gets of the services. One made while the
    /// worker connects may come twice.
    async fn call(&mut self, id: &str) -> (String, Option<Box<ServiceAccess>>) {
        loop {
            let text = tokio::time::timeout(PATIENCE, self.heard.recv()).await.unwrap().unwrap();
            if let ControllerMsg::Exec { exec_id, services, .. } = ControllerMsg::from_json(&text).unwrap()
                && exec_id == id
            {
                return (text, services);
            }
        }
    }

    /// The variables the command of the call `id` has, and the secret in them.
    async fn variables(&mut self, id: &str) -> (HashMap<String, String>, String) {
        let (text, access) = self.call(id).await;
        assert!(!holds(text.as_bytes(), CENSUS_KEY) && !holds(text.as_bytes(), PVE_SECRET), "{text}");
        let access = access.unwrap();
        let vars = access.vars.iter().map(|v| (v.env.clone(), access.address(&self.base, &v.service))).collect();
        (vars, access.secret().to_owned())
    }

    fn done(&self, exec_id: &str) {
        let output = ToolOutput::ok("done");
        self.say.send(WorkerMsg::ExecDone { exec_id: exec_id.to_owned(), output, duration_ms: 1 }).unwrap();
    }
}

/// An answer as the command gets it, head and all.
#[derive(Debug)]
struct Got {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Got {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    /// The word of a refusal, which says in plain words what is wrong.
    fn refusal(&self) -> (u16, String) {
        let body = self.json();
        assert_eq!(body["from"], "andaime", "{body}");
        assert!(body["error"].as_str().unwrap().len() > 10, "{body}");
        (self.status, body["code"].as_str().unwrap().to_owned())
    }
}

/// Asks as a program that tidies up no address would: the bytes go out as they are.
async fn raw(address: &str, method: &str, rest: &str, headers: &str, body: &[u8]) -> Got {
    let (at, path) = address.strip_prefix("http://").unwrap().split_once('/').unwrap();
    let mut stream = TcpStream::connect(at).await.unwrap();
    let head = format!("{method} /{path}{rest} HTTP/1.1\r\nHost: {at}\r\nConnection: close\r\n{headers}\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    // One that is turned away early may close before it has read everything.
    let _ = stream.write_all(body).await;
    let mut all = Vec::new();
    let _ = stream.read_to_end(&mut all).await;
    for secret in [CENSUS_KEY, PVE_SECRET] {
        assert!(!holds(&all, secret), "a key came back: {}", String::from_utf8_lossy(&all));
    }
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").expect("a whole head");
    let head = String::from_utf8_lossy(&all[..end]).to_ascii_lowercase();
    let mut body = all[end + 4..].to_vec();
    if head.contains("transfer-encoding: chunked") {
        body = unchunked(&body);
    }
    Got { status: head.split(' ').nth(1).unwrap().parse().unwrap(), head, body }
}

fn unchunked(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line = rest.windows(2).position(|w| w == b"\r\n").expect("a chunk's length");
        let n = usize::from_str_radix(std::str::from_utf8(&rest[..line]).unwrap(), 16).unwrap();
        if n == 0 {
            return out;
        }
        out.extend(&rest[line + 2..line + 2 + n]);
        rest = &rest[line + 2 + n + 2..];
    }
}

/// `text` as one masked WebSocket frame, as a client sends it.
fn frame(text: &str) -> Vec<u8> {
    let mask = [7u8, 1, 9, 3];
    let mut out = vec![0x81, 0x80 | 127];
    out.extend(u64::try_from(text.len()).unwrap().to_be_bytes());
    out.extend(mask);
    out.extend(text.bytes().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
    out
}

/// The next text frame; `None` once the controller has closed the connection.
async fn next_text(s: &mut (impl AsyncReadExt + Unpin)) -> Option<String> {
    loop {
        let op = s.read_u8().await.ok()? & 0x0f;
        let len = match s.read_u8().await.ok()? & 0x7f {
            126 => u64::from(s.read_u16().await.ok()?),
            127 => s.read_u64().await.ok()?,
            n => u64::from(n),
        };
        let mut payload = vec![0u8; usize::try_from(len).unwrap()];
        s.read_exact(&mut payload).await.ok()?;
        match op {
            1 => return Some(String::from_utf8(payload).unwrap()),
            8 => return None,
            _ => {}
        }
    }
}

// ---- the tests ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_api_answers_its_one_question_and_no_key_comes_near_the_command() {
    let w = World::start().await;
    let who = w.enroll("scripted").await;
    let mut worker = Worker::open(&w, &who, false).await;
    w.command("fieldwork", &who.worker_id, "builder-01.1.1.0", "sh test.sh").await;
    let (vars, code) = worker.variables("builder-01.1.1.0").await;
    assert_eq!(vars.keys().collect::<Vec<_>>(), ["CENSUS_URL"], "the other service is another project's");
    let url = &vars["CENSUS_URL"];

    let count = raw(url, "GET", "/api/v1/count?country=BR&name=a%20b", "X-API-Key: my-own\r\n", b"").await;
    assert_eq!((count.status, &count.json()["count"]), (200, &json!(42)), "{count:?}");
    // The service got the key alone in its header, and repeated it: the command sees stars.
    let (line, headers, _) = w.census.last();
    assert_eq!(line, "GET /api/v1/count?country=BR&name=a%20b");
    assert_eq!(headers.get_all("x-api-key").iter().collect::<Vec<_>>(), [CENSUS_KEY]);
    assert_eq!(count.json()["sent"]["x-api-key"], "*".repeat(CENSUS_KEY.len()));
    assert!(count.head.contains("link: ") && !count.head.contains("x-account"), "{}", count.head);

    for (method, rest, code) in [
        ("GET", "/api/v1/search?q=a", "not_allowed"),
        ("GET", "/api/v1/count/../search", "bad_path"),
        ("GET", "/api/v1/./count", "bad_path"),
        ("GET", "/api/v1/count/%2e%2e/search", "bad_path"),
        ("GET", "/api/v1/count%2F..%2Fsearch", "bad_path"),
        ("GET", "/api/v1%2Fcount", "not_allowed"),
        ("GET", "//api/v1/count", "bad_path"),
        ("GET", "/api//v1/count", "bad_path"),
        ("GET", "/api/v1/count/", "not_allowed"),
        ("GET", "/API/v1/count", "not_allowed"),
        ("GET", "/api/v1/COUNT", "not_allowed"),
        ("GET", "", "not_allowed"),
        ("POST", "/api/v1/count", "not_allowed"),
        ("HEAD", "/api/v1/count", ""),
        ("OPTIONS", "/api/v1/count", "not_allowed"),
        ("TRACE", "/api/v1/count", "not_allowed"),
        ("get", "/api/v1/count", "not_allowed"),
        ("GET", "/.place", "no_places"),
    ] {
        let got = raw(url, method, rest, "", b"").await;
        if method == "HEAD" {
            assert_eq!((got.status, got.body.len()), (403, 0), "an answer to HEAD has no body");
            continue;
        }
        assert_eq!(got.refusal().1, code, "{method} {rest}");
        if code == "not_allowed" {
            assert_eq!(got.json()["allowed"], json!(["GET /api/v1/count"]), "it says what is");
        }
    }
    // Out of the service's address altogether: that is no address of a call.
    let base = url.strip_suffix("/census").unwrap();
    assert_eq!(raw(base, "GET", "/proxmox/api2/json/version", "", b"").await.refusal().1, "no_such_service");
    assert_eq!(raw(base, "GET", "/../git/fieldwork.git", "", b"").await.status, 404);
    assert_eq!(w.census.lines().len(), 1, "nothing else reached the service: {:?}", w.census.lines());

    // Three a day, of which one is gone.
    for _ in 0..2 {
        assert_eq!(raw(url, "GET", "/api/v1/count?q=a", "", b"").await.status, 200);
    }
    let spent = raw(url, "GET", "/api/v1/count?q=a", "", b"").await;
    assert_eq!(spent.refusal(), (429, "too_many_today".into()));
    let said = spent.json()["error"].as_str().unwrap().to_owned();
    assert!(said.contains("3 requests a day") && spent.head.contains("retry-after: "), "{said}");

    worker.done("builder-01.1.1.0");
    w.ctl.hub.wait_exec("builder-01.1.1.0", PATIENCE).await.unwrap().unwrap();
    assert_eq!(raw(url, "GET", "/api/v1/count?q=a", "", b"").await.refusal(), (403, "call_ended".into()));
    assert_eq!(w.census.lines().len(), 3);
    worker.relay.close().await;
    w.nothing_leaked(&[&code]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxmox_with_its_own_certificate_takes_long_uploads_and_gives_out_places() {
    let w = World::start().await;
    let who = w.enroll("scripted").await;
    let mut worker = Worker::open(&w, &who, false).await;
    w.command("bookshop", &who.worker_id, "builder-01.1.1.0", "make test").await;
    let (vars, code) = worker.variables("builder-01.1.1.0").await;
    w.command("second", &who.worker_id, "tester-01.1.1.0", "make test").await;
    let (other, other_code) = worker.variables("tester-01.1.1.0").await;
    let (url, other) = (&vars["PROXMOX_URL"], &other["PROXMOX_URL"]);

    let version = raw(url, "GET", "/api2/json/version", "Authorization: Bearer mine\r\n", b"").await;
    assert_eq!(version.status, 200, "{version:?}");
    let (_, headers, _) = w.proxmox.last();
    assert_eq!(headers["authorization"], format!("PVEAPIToken=tester@pve!andaime={PVE_SECRET}"));
    // A task's id and a volume's name go through as Proxmox writes them.
    let task = "/api2/json/nodes/pve/tasks/UPID:pve:000A:00B1:6789:qmcreate:9100:tester@pve!andaime:/status";
    let volume = "/api2/json/nodes/pve/storage/local/content/local:iso%2Fa.iso";
    for path in [task, volume] {
        assert_eq!(raw(url, "GET", path, "", b"").await.status, 200);
        assert_eq!(w.proxmox.last().0, format!("GET {path}"));
    }
    assert_eq!(raw(url, "DELETE", "/api2/json/nodes/pve/qemu/9100?purge=1", "", b"").await.status, 200);
    let keys = raw(url, "POST", "/api2/json/access/users/tester@pve/token/more", "Content-Length: 0\r\n", b"").await;
    assert_eq!(keys.refusal(), (403, "not_allowed".into()));

    // Larger than what is held in memory, so it can only have gone through piece by piece.
    let image = vec![b'i'; 40 << 20];
    let upload = "/api2/json/nodes/pve/storage/local/upload";
    let length = format!("Content-Length: {}\r\n", image.len());
    let up = raw(url, "POST", upload, &length, &image).await;
    assert_eq!(up.status, 200, "{}", up.head);
    let (_, headers, got) = w.proxmox.last();
    assert_eq!(got, image.len());
    // Proxmox takes no chunked body: it is told the length its sender gave.
    assert_eq!(headers["content-length"], image.len().to_string());
    assert!(headers.get("transfer-encoding").is_none());
    let long = raw(url, "GET", "/api2/json/long", "", b"").await;
    assert_eq!((long.status, long.body.len()), (200, LONG));

    // One place, two projects.
    let mine = raw(url, "GET", "/.place", "", b"").await;
    let place = mine.json();
    assert_eq!((&place["place"], &place["ids"]), (&json!(1), &json!("9100-9119")));
    assert!(place["until"].as_str().unwrap().contains("this command ends"), "{place}");
    let theirs = async { raw(other, "GET", "/.place", "", b"").await };
    let ends = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        worker.done("builder-01.1.1.0");
    };
    let (theirs, ()) = tokio::time::timeout(PATIENCE, async { tokio::join!(theirs, ends) }).await.unwrap();
    assert_eq!(theirs.json(), mine.json(), "it waited until the first call ended");
    assert_eq!(raw(url, "GET", "/api2/json/version", "", b"").await.refusal(), (403, "call_ended".into()));

    // The worker is revoked: its certificate opens nothing any more, whatever the token.
    assert!(w.ctl.hub.revoke(&who.worker_id).await.unwrap());
    assert_ne!(raw(other, "GET", "/api2/json/version", "", b"").await.status, 200);
    worker.relay.close().await;
    w.nothing_leaked(&[&code, &other_code]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_from_before_this_runs_its_calls_as_ever() {
    let w = World::start().await;
    let who = w.enroll("scripted").await;
    let mut worker = Worker::open(&w, &who, true).await;
    w.command("fieldwork", &who.worker_id, "builder-01.1.1.0", "make test").await;
    let (text, access) = worker.call("builder-01.1.1.0").await;
    assert!(access.is_none());
    let message: Value = serde_json::from_str(&text).unwrap();
    assert!(message.get("services").is_none(), "it is sent nothing it does not know: {message}");
    assert_eq!(message["input"]["command"], "make test");
    worker.done("builder-01.1.1.0");
    let row = w.ctl.hub.wait_exec("builder-01.1.1.0", PATIENCE).await.unwrap().unwrap();
    assert_eq!(row.output.unwrap().content, "done");
    worker.relay.close().await;
    w.stop.cancel();
}

/// The whole of it: a worker runs a command with its own `shell`, and the command asks with curl
/// and prints all it can see.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_real_workers_command_uses_the_service_and_sees_no_key() {
    if !cfg!(unix) {
        eprintln!("skipped: a worker runs commands only on Unix");
        return;
    }
    let w = World::start().await;
    let worker = tokio::spawn(andaime_worker::run(w.worker("box").await, w.stop.clone()));
    let live = async {
        while w.ctl.hub.live_workers().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(PATIENCE, live).await.expect("the worker comes online");
    let id = w.ctl.hub.live_workers()[0].id.clone();
    // The last line gives the address away in a form that is not masked: that is how this test knows it.
    let command = "env; echo \"url=$CENSUS_URL\"; curl -sS \"$CENSUS_URL/api/v1/count?q=a\"; echo; \
                   curl -sS \"$CENSUS_URL/api/v1/search\"; echo; echo \"$CENSUS_URL\" | rev";
    w.command("fieldwork", &id, "builder-01.1.1.0", command).await;
    let row = w.ctl.hub.wait_exec("builder-01.1.1.0", PATIENCE).await.unwrap().unwrap();
    let said = row.output.unwrap().content;
    assert!(said.contains("\"count\":42") && said.contains("not_allowed"), "{said}");
    assert!(said.contains("url=http://127.0.0.1:"), "{said}");
    assert_eq!(w.census.lines(), ["GET /api/v1/count?q=a"]);
    // The address is good for this one call; what it prints of it has stars for the code.
    assert!(said.contains("builder-01.1.1.0.***") && !holds(said.as_bytes(), CENSUS_KEY), "{said}");
    let address: String = said.lines().find(|l| l.starts_with("susnec/")).unwrap().chars().rev().collect();
    let code = address.rsplit_once('.').unwrap().1.strip_suffix("/census").unwrap();
    assert!(code.len() > 40 && !holds(said.as_bytes(), code), "{said}");
    w.stop.cancel();
    tokio::time::timeout(PATIENCE, worker).await.expect("the worker stops").unwrap().unwrap();
    w.nothing_leaked(&[code]).await;
}
