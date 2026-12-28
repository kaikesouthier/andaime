//! The go-between with a real store and hub, and a service that repeats all it is sent. The way
//! from a worker's relay to here is in `tests/services.rs`.

use super::*;
use crate::hub::Hub;
use crate::hub::testing::{enroll_as, hub_with_worker};
use andaime_core::ToolOutput;
use andaime_proto::{Capabilities, ControllerMsg, SERVICE_PATH};
use andaime_store::NewExec;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt as _;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::Path;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The value of the key's header, and the part of it that is the secret itself.
const VALUE: &str = "PVEAPIToken=test@pve!andaime=0b1c-5ecre7-9f3e-77aa";
const SECRET: &str = "0b1c-5ecre7-9f3e-77aa";

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

const QUICK: Times = Times {
    connect: ms(2000),
    answer: ms(700),
    idle: ms(300),
    place: ms(300),
    turn: ms(250),
    away: ms(400),
    retry: (ms(50), ms(200)),
    look: ms(25),
};

/// What a service was asked: the method, the path with its query, and the headers.
type Seen = Arc<Mutex<Vec<(String, String, HeaderMap)>>>;

/// A service that repeats the headers and the body it gets, in its own.
async fn service(State(seen): State<Seen>, request: Request) -> Response {
    let (head, body) = request.into_parts();
    let body = to_bytes(body, 1 << 20).await.unwrap_or_default();
    let target = head.uri.path_and_query().map_or_else(String::new, ToString::to_string);
    seen.lock().unwrap().push((head.method.to_string(), target, head.headers.clone()));
    match head.uri.path() {
        "/v2/api/moved" => (StatusCode::FOUND, [(header::LOCATION, "/v2/api/secret")]).into_response(),
        "/v2/api/hang" => std::future::pending().await,
        "/v2/api/held" => {
            let_go(seen, "answer").await;
            "held".into_response()
        }
        "/v2/api/held-half" => {
            let half = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from("half"))]);
            let rest = futures::stream::once(async move {
                let_go(seen, "rest").await;
                Ok(Bytes::from(" and half"))
            });
            Body::from_stream(futures::StreamExt::chain(half, rest)).into_response()
        }
        "/v2/api/half" => {
            let half = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from("half"))]);
            Body::from_stream(futures::StreamExt::chain(half, futures::stream::pending())).into_response()
        }
        "/v2/api/packed" => ([(header::CONTENT_ENCODING, "gzip")], "packed").into_response(),
        _ => {
            let sent: BTreeMap<String, String> = head
                .headers
                .iter()
                .map(|(name, value)| (name.to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
                .collect();
            let repeated = head.headers.get(header::AUTHORIZATION).cloned();
            let body = json!({"headers": sent, "body": String::from_utf8_lossy(&body)}).to_string();
            let mut response = (StatusCode::CREATED, body).into_response();
            response.headers_mut().extend(repeated.map(|key| (header::HeaderName::from_static("x-you-sent"), key)));
            response
        }
    }
}

/// The method of what a test itself notes, for a service that waits for it.
const GO: &str = "go";

/// Waits until the test lets go of `what`.
async fn let_go(seen: Seen, what: &'static str) {
    while !seen.lock().unwrap().iter().any(|(method, target, _)| method == GO && target == what) {
        tokio::time::sleep(ms(10)).await;
    }
}

async fn serve(seen: &Seen) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(service).with_state(Arc::clone(seen));
    tokio::spawn(async move { axum::serve(listener, app).await });
    addr
}

/// A controller with the service `api` for the project `mine`, and a worker with calls.
struct World {
    dir: tempfile::TempDir,
    hub: Arc<Hub>,
    config: Config,
    services: Arc<Services>,
    seen: Seen,
    worker: String,
    session: mpsc::Receiver<ControllerMsg>,
    /// The run of `mine`.
    run: i64,
    tending: Option<(CancellationToken, JoinHandle<()>)>,
}

fn relays() -> Capabilities {
    Capabilities { services: true, ..Capabilities::default() }
}

fn config(dir: &Path, url: &str, more: &str) -> Config {
    let header = dir.join("api.header");
    std::fs::write(&header, format!("Authorization: {VALUE}\n")).unwrap();
    let text = format!(
        "[controller]\ndata_dir = '{}'\n[services.api]\nurl = '{url}'\nprojects = ['mine']\nenv = 'TEST_API_URL'\n\
         header_file = '{}'\nallow = ['GET /api/**', 'POST /api/vms/*']\n{more}",
        dir.join("data").display(),
        header.display(),
    );
    toml::from_str::<Config>(&text).unwrap().validated().unwrap()
}

/// With `more` in the section of the service.
async fn world(more: &str) -> World {
    let seen = Seen::default();
    let addr = serve(&seen).await;
    world_at(&format!("http://{addr}/v2"), more, seen).await
}

async fn world_at(url: &str, more: &str, seen: Seen) -> World {
    world_timed(url, more, seen, QUICK).await
}

async fn world_timed(url: &str, more: &str, seen: Seen, times: Times) -> World {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), url, more);
    andaime_pki::create_private_dir(&config.controller.data_dir).unwrap();
    let (hub, worker) = hub_with_worker(dir.path()).await;
    let store = hub.store().clone();
    let services = Services::open_with(&config, &Env::default(), store, times).await.unwrap().unwrap();
    hub.set_services(Arc::clone(&services));
    let session = hub.attach(&worker, relays());
    let run = hub.store().new_run("mine").await.unwrap().id;
    let mut world = World { dir, hub, config, services, seen, worker, session, run, tending: None };
    world.tend();
    world
}

impl World {
    fn tend(&mut self) {
        let stop = CancellationToken::new();
        let tending = tokio::spawn(Arc::clone(&self.services).tend(Arc::clone(&self.hub), stop.clone()));
        self.tending = Some((stop, tending));
    }

    async fn stop(&mut self) {
        if let Some((stop, tending)) = self.tending.take() {
            stop.cancel();
            tending.await.unwrap();
        }
    }

    /// As when the controller stops and starts: what it knew is what the store has.
    async fn restart(&mut self) {
        self.stop().await;
        let store = self.hub.store().clone();
        self.services = Services::open_with(&self.config, &Env::default(), store, QUICK).await.unwrap().unwrap();
        self.tend();
    }

    async fn start(&self, run: Option<i64>, worker: &str, id: &str, tool: &str) {
        let new = NewExec {
            id: Some(id.to_owned()),
            worker_id: worker.to_owned(),
            tool: tool.to_owned(),
            input: json!({"command": "sh test.sh"}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "builder-01".into(),
        };
        self.hub.exec_of(run, new, None).await.unwrap();
    }

    /// What the worker got with the call it was sent last.
    async fn given(&mut self) -> Option<Box<ServiceAccess>> {
        loop {
            let next = tokio::time::timeout(ms(5000), self.session.recv()).await.unwrap().unwrap();
            if let ControllerMsg::Exec { services, .. } = next {
                return services;
            }
        }
    }

    /// Starts a command of `mine`: its token.
    async fn call(&mut self, id: &str) -> String {
        self.start(Some(self.run), &self.worker.clone(), id, "shell").await;
        self.given().await.unwrap().token
    }

    async fn end(&self, id: &str) {
        self.hub.answered(&self.worker, id, ToolOutput::ok("done")).await;
    }

    /// Asks as `request` says, from the worker, at an address with `token`.
    async fn send(
        &self,
        worker: &str,
        token: &str,
        rest: &str,
        request: axum::http::request::Builder,
        body: Body,
    ) -> Answer {
        let request = request.uri(format!("{SERVICE_PATH}/{token}/{rest}")).body(body).unwrap();
        let response = self.services.answer(worker, request).await;
        let (head, body) = response.into_parts();
        let body = to_bytes(body, 1 << 20).await.map(|b| String::from_utf8_lossy(&b).into_owned());
        Answer {
            status: head.status.as_u16(),
            headers: head.headers,
            body: body.unwrap_or_else(|_| "broken off".into()),
        }
    }

    async fn ask(&self, method: &str, token: &str, rest: &str) -> Answer {
        self.send(&self.worker, token, rest, Request::builder().method(method), Body::empty()).await
    }

    async fn get(&self, token: &str, rest: &str) -> Answer {
        self.ask("GET", token, rest).await
    }

    fn asked(&self) -> usize {
        self.seen.lock().unwrap().iter().filter(|(method, ..)| method != GO).count()
    }

    /// Lets the service go on with `what` it holds back.
    fn go(&self, what: &str) {
        self.seen.lock().unwrap().push((GO.into(), what.into(), HeaderMap::new()));
    }

    fn uses(&self) -> ServiceUse {
        self.services.used_by("mine").remove(0)
    }

    /// Everything the controller wrote, the files the key and the codes come from left out.
    async fn written(&mut self) -> Vec<u8> {
        self.stop().await;
        self.hub.store().clone().close().await;
        let mut all = Vec::new();
        let mut dirs = vec![self.dir.path().to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if !path.ends_with("api.header") && !path.ends_with(SERVICES_KEY_FILE) {
                    all.extend(std::fs::read(path).unwrap());
                }
            }
        }
        all
    }
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }

    /// The status and the word of a refusal.
    fn refusal(&self) -> (u16, String) {
        let body = self.json();
        assert_eq!(body["from"], "andaime", "{body}");
        assert!(!body["error"].as_str().unwrap().is_empty());
        (self.status, body["code"].as_str().unwrap().to_owned())
    }
}

fn holds(all: &[u8], what: &str) -> bool {
    all.windows(what.len()).any(|w| w == what.as_bytes())
}

/// Waits until `true` comes out of `done`: a machine with much to do takes seconds to start the
/// program that tidies up.
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let began = std::time::Instant::now();
    while began.elapsed() < ms(60_000) {
        if done().await {
            return;
        }
        tokio::time::sleep(ms(25)).await;
    }
    panic!("never happened: {what}");
}

/// Collects what is logged on this thread.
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

impl Log {
    fn start() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[tokio::test]
async fn a_request_goes_out_with_the_key_and_comes_back_without_it() {
    let (log, _guard) = Log::start();
    let mut w = world("answer_headers = ['X-You-Sent']").await;
    let token = w.call("builder-01.1.1.0").await;
    let request = Request::builder()
        .method("POST")
        .header("Authorization", "Bearer my-own")
        .header("Host", "172.17.0.1:7311")
        .header("Connection", "keep-alive, X-Hop")
        .header("X-Hop", "1")
        .header("Cookie", "a=b")
        .header("X-Mine", "kept");
    let answer = w.send(&w.worker, &token, "api/api/vms/9100?full=1&x=%2F", request, Body::from("name=a")).await;
    assert_eq!(answer.status, 201, "{}", answer.body);

    let (method, target, headers) = w.seen.lock().unwrap().remove(0);
    assert_eq!((method.as_str(), target.as_str()), ("POST", "/v2/api/vms/9100?full=1&x=%2F"));
    assert_eq!(headers.get_all("authorization").iter().collect::<Vec<_>>(), [VALUE]);
    assert!(headers["host"].to_str().unwrap().starts_with("127.0.0.1:"), "{headers:?}");
    assert_eq!((&headers["x-mine"], &headers["cookie"]), (&"kept".parse().unwrap(), &"a=b".parse().unwrap()));
    assert!(headers.get("x-hop").is_none());

    // The service repeats the key in a header and in its body.
    let sent_back = answer.json();
    assert_eq!(sent_back["body"], "name=a");
    let masked = "*".repeat(VALUE.len());
    assert_eq!(sent_back["headers"]["authorization"], masked);
    assert_eq!(answer.headers["x-you-sent"], masked);

    let uses = w.uses();
    assert_eq!((uses.allowed, uses.refused, uses.failed), (1, 0, 0));
    assert_eq!((uses.last_by.as_deref(), uses.last_at.is_some()), (Some("builder-01"), true));
    w.end("builder-01.1.1.0").await;

    // Neither the key nor the token is in anything that stays.
    let code = token.rsplit_once('.').unwrap().1.to_owned();
    let written = w.written().await;
    assert!(holds(&written, "builder-01.1.1.0"), "this looks where the calls are");
    let logged = log.text();
    assert!(logged.contains("connecting to"), "this sees what the client logs: {logged}");
    for secret in [SECRET, code.as_str()] {
        assert!(!holds(&written, secret));
        assert!(!logged.contains(secret));
    }
}

#[tokio::test]
async fn only_an_open_call_of_the_project_on_its_worker_is_served() {
    let mut w = world("").await;
    let token = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&token, "api/api/x").await.status, 201);

    // A code of another call, one that was made up, and none.
    let code = token.rsplit_once('.').unwrap().1;
    for wrong in [format!("builder-01.1.2.0.{code}"), format!("builder-01.1.1.0.{}", "A".repeat(43)), "x".into()] {
        assert_eq!(w.get(&wrong, "api/api/x").await.refusal(), (403, "unknown_address".into()), "{wrong}");
    }
    // Another worker has the right token.
    let other = enroll_as(w.hub.store(), "b").await;
    let stolen = w.send(&other, &token, "api/api/x", Request::builder(), Body::empty()).await;
    assert_eq!(stolen.refusal(), (403, "unknown_address".into()));
    // A service it has not.
    let missing = w.get(&token, "nothing/x").await;
    assert_eq!(missing.refusal(), (404, "no_such_service".into()));
    assert!(missing.body.contains("api"), "{}", missing.body);

    w.end("builder-01.1.1.0").await;
    assert_eq!(w.get(&token, "api/api/x").await.refusal(), (403, "call_ended".into()));
    assert_eq!(w.asked(), 1, "none of these reached the service");
}

#[tokio::test]
async fn only_commands_of_the_projects_runs_get_an_address() {
    let mut w = world("").await;
    let worker = w.worker.clone();
    w.start(Some(w.run), &worker, "builder-01.1.1.0", "shell").await;
    let access = w.given().await.unwrap();
    assert_eq!(access.vars, [ServiceVar { env: "TEST_API_URL".into(), service: "api".into() }]);
    let sent = serde_json::to_string(&w.hub.store().exec("builder-01.1.1.0").await.unwrap().unwrap().input).unwrap();
    assert!(!sent.contains("TEST_API_URL"), "the call's row says nothing of it: {sent}");
    // An agent runs its tests with `test`, and `look` starts the project's server.
    for (n, tool) in ["test", "look"].into_iter().enumerate() {
        w.start(Some(w.run), &worker, &format!("builder-01.2.{n}.0"), tool).await;
        assert!(w.given().await.is_some(), "{tool}");
    }
    // The owner's own call, a tool that runs no command, and another project's command.
    w.start(None, &worker, "x_owner", "shell").await;
    assert!(w.given().await.is_none());
    w.start(Some(w.run), &worker, "builder-01.1.2.0", "read").await;
    assert!(w.given().await.is_none());
    let theirs = w.hub.store().new_run("theirs").await.unwrap().id;
    w.start(Some(theirs), &worker, "their-01.1.1.0", "shell").await;
    assert!(w.given().await.is_none());
    // Even with a token for it, which nobody is given.
    let token = w.services.tokens.of("their-01.1.1.0");
    assert_eq!(w.get(&token, "api/api/x").await.refusal(), (404, "no_such_service".into()));
    assert_eq!(w.asked(), 0);
    assert!(w.services.used_by("theirs").is_empty());
}

#[tokio::test]
async fn a_worker_that_cannot_relay_gets_its_calls_without_addresses() {
    let (log, _guard) = Log::start();
    let mut w = world("").await;
    w.session = w.hub.attach(&w.worker, Capabilities::default());
    let worker = w.worker.clone();
    for id in ["builder-01.1.1.0", "builder-01.1.2.0"] {
        w.start(Some(w.run), &worker, id, "shell").await;
        assert!(w.given().await.is_none(), "{id}");
    }
    assert_eq!(log.text().matches("too old to relay").count(), 1, "said once");
}

#[tokio::test]
async fn what_is_not_allowed_is_said_with_what_is() {
    let mut w = world("max_body_kb = 1").await;
    let token = w.call("builder-01.1.1.0").await;
    for (method, path) in [("DELETE", "api/x"), ("GET", "access/users"), ("POST", "api/vms/1/stop"), ("GET", "")] {
        let answer = w.ask(method, &token, &format!("api/{path}")).await;
        assert_eq!(answer.refusal(), (403, "not_allowed".into()), "{method} {path}");
        assert_eq!(answer.json()["allowed"], json!(["GET /api/**", "POST /api/vms/*"]));
    }
    for path in ["api/../access", "api/%2e%2e/access", "api/..%2faccess", "api//x", "api/a%5Cb", "api/%zz"] {
        assert_eq!(w.get(&token, &format!("api/{path}")).await.refusal(), (400, "bad_path".into()), "{path}");
    }
    // Too long, with its length and without.
    let long = || Body::from(vec![b'a'; 1025]);
    let post = || Request::builder().method("POST");
    let told = w.send(&w.worker, &token, "api/api/vms/1", post().header("Content-Length", "1025"), long()).await;
    let untold = w.send(&w.worker, &token, "api/api/vms/1", post(), long()).await;
    assert_eq!(told.refusal(), (413, "body_too_large".into()));
    assert_eq!(untold.refusal(), (413, "body_too_large".into()));
    assert_eq!(w.asked(), 0);
    assert_eq!(w.uses().refused, 12);
}

#[tokio::test]
async fn an_upload_takes_as_long_as_it_moves() {
    let mut w = world("max_body_kb = 65536").await;
    let token = w.call("builder-01.1.1.0").await;
    let post = || Request::builder().method("POST");
    // A second and a half in pieces, with 700 ms for an answer.
    let slow = futures::stream::unfold(0, |n| async move {
        tokio::time::sleep(ms(250)).await;
        (n < 6).then(|| (Ok::<_, std::io::Error>(Bytes::from("ab")), n + 1))
    });
    let request = post().header("Content-Length", "12");
    let answer = w.send(&w.worker, &token, "api/api/vms/1", request, Body::from_stream(slow)).await;
    assert_eq!((answer.status, &answer.json()["body"]), (201, &json!("abababababab")), "{}", answer.body);
    assert_eq!(answer.json()["headers"]["content-length"], "12");
    // One that stops in the middle is given up.
    let stuck = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from("ab"))]).chain(futures::stream::pending());
    let request = post().header("Content-Length", "12");
    let answer = w.send(&w.worker, &token, "api/api/vms/1", request, Body::from_stream(stuck)).await;
    assert_eq!(answer.refusal(), (504, "service_timed_out".into()));
    // Without its length it is held in memory, so it cannot be as long as the service would take.
    let answer = w.send(&w.worker, &token, "api/api/vms/1", post(), Body::from(vec![b'a'; (16 << 20) + 1])).await;
    assert_eq!(answer.refusal(), (411, "length_required".into()));
    assert!(answer.body.contains("Content-Length"), "{}", answer.body);
}

#[tokio::test]
async fn all_users_together_keep_to_the_rate() {
    let mut w = world("per_minute = 2").await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    assert_eq!(w.get(&one, "api/api/x").await.status, 201);
    assert_eq!(w.get(&two, "api/nothing").await.refusal().1, "not_allowed", "which does not count");
    assert_eq!(w.get(&two, "api/api/x").await.status, 201);
    let third = w.get(&one, "api/api/x").await;
    assert_eq!(third.refusal(), (429, "too_many".into()));
    let wait: u64 = third.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((50..=61).contains(&wait), "{wait}");
    assert_eq!(w.asked(), 2);
}

/// A paid data service of which only one question may be asked.
#[tokio::test]
async fn a_service_with_one_question_answers_no_other() {
    let seen = Seen::default();
    let addr = serve(&seen).await;
    let mut w = world_at(&format!("http://{addr}"), "per_day = 2\n", seen).await;
    let mut config = w.config.clone();
    config.services.get_mut("api").unwrap().allow = vec!["GET /api/v1/count".into()];
    w.config = config.validated().unwrap();
    w.restart().await;
    let token = w.call("builder-01.1.1.0").await;
    let count = w.get(&token, "api/api/v1/count?q=a%20b&exclude=c").await;
    assert_eq!(count.status, 201);
    assert!(count.headers.get("x-you-sent").is_none(), "a header nobody asked for stays behind: {:?}", count.headers);
    assert_eq!(w.seen.lock().unwrap()[0].1, "/api/v1/count?q=a%20b&exclude=c");
    for (method, path, code) in [
        ("GET", "api/v1/search?q=a", "not_allowed"),
        ("GET", "api/v1/host/192.0.2.1", "not_allowed"),
        ("GET", "api/v1/count/", "not_allowed"),
        ("GET", "api/v1/count/x", "not_allowed"),
        ("GET", "API/V1/COUNT", "not_allowed"),
        ("GET", "api/v1/Count", "not_allowed"),
        ("GET", "api/v1/count%3Fq=a", "not_allowed"),
        ("POST", "api/v1/count", "not_allowed"),
        ("HEAD", "api/v1/count", "not_allowed"),
        ("get", "api/v1/count", "not_allowed"),
        ("GET", "api/v1/count/../search", "bad_path"),
        ("GET", "api/v1/%2e%2e/v1/search", "bad_path"),
        ("GET", "api/v1/count%2f..%2fsearch", "bad_path"),
        ("GET", "api/v1/count%2F", "bad_path"),
        ("GET", "api/v1%2Fcount", "not_allowed"),
        ("GET", "api%2Fv1%2Fcount", "not_allowed"),
        ("GET", "api/v1/count%2Fsearch", "not_allowed"),
        ("GET", "api//v1/count", "bad_path"),
        ("GET", "/api/v1/count", "bad_path"),
    ] {
        assert_eq!(w.ask(method, &token, &format!("api/{path}")).await.refusal().1, code, "{method} {path}");
    }
    assert_eq!(w.asked(), 1);

    // The day's requests are counted across a restart, and what was refused is not among them.
    w.restart().await;
    assert_eq!(w.get(&token, "api/api/v1/count?q=b").await.status, 201);
    let spent = w.get(&token, "api/api/v1/count?q=c").await;
    assert_eq!(spent.refusal(), (429, "too_many_today".into()));
    assert!(spent.body.contains("2 requests a day") && spent.headers.contains_key("retry-after"), "{}", spent.body);
    let uses = w.uses();
    assert_eq!((uses.today, uses.per_day, w.asked()), (2, Some(2), 2));
}

#[tokio::test]
async fn only_so_many_are_asked_at_once() {
    let seen = Seen::default();
    let addr = serve(&seen).await;
    // The first is held for as long as the second takes to be turned away, however busy the machine is.
    let times = Times { answer: ms(60_000), idle: ms(60_000), turn: ms(1500), ..QUICK };
    let mut w = world_timed(&format!("http://{addr}/v2"), "at_once = 1", seen, times).await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    let (held, turned_away) = tokio::join!(w.get(&one, "api/api/held"), async {
        until("the first is on its way", async || w.asked() == 1).await;
        let answer = w.get(&two, "api/api/x").await;
        w.go("answer");
        answer
    });
    assert_eq!((held.status, held.body.as_str()), (200, "held"));
    assert_eq!(turned_away.refusal(), (429, "too_many_at_once".into()));
    // An answer that is still coming counts.
    let (half, turned_away) = tokio::join!(w.get(&one, "api/api/held-half"), async {
        until("the first is on its way", async || w.asked() == 2).await;
        tokio::time::sleep(ms(50)).await;
        let answer = w.get(&two, "api/api/x").await;
        w.go("rest");
        answer
    });
    assert_eq!((half.status, half.body.as_str()), (200, "half and half"));
    assert_eq!(turned_away.refusal(), (429, "too_many_at_once".into()));
    // Those that need not wait long do not notice.
    let (a, b, c) = tokio::join!(w.get(&one, "api/api/x"), w.get(&two, "api/api/y"), w.get(&two, "api/api/z"));
    assert_eq!([a.status, b.status, c.status], [201; 3]);
    assert_eq!(w.asked(), 5);
}

#[tokio::test]
async fn a_service_that_misbehaves_costs_a_clear_answer() {
    let mut w = world("").await;
    let token = w.call("builder-01.1.1.0").await;
    let moved = w.get(&token, "api/api/moved").await;
    assert_eq!((moved.status, &moved.headers["location"]), (302, &"/v2/api/secret".parse().unwrap()));
    assert_eq!(w.asked(), 1, "it is not followed");
    assert_eq!(w.get(&token, "api/api/hang").await.refusal(), (504, "service_timed_out".into()));
    assert_eq!(w.get(&token, "api/api/packed").await.refusal(), (502, "service_failed".into()));
    let half = w.get(&token, "api/api/half").await;
    assert_eq!((half.status, half.body.as_str()), (200, "broken off"));
    let uses = w.uses();
    assert_eq!((uses.allowed, uses.failed), (2, 2));

    std::fs::remove_file(w.dir.path().join("api.header")).unwrap();
    let keyless = w.get(&token, "api/api/x").await;
    assert_eq!(keyless.refusal(), (503, "no_key".into()));
    assert!(!keyless.body.contains("api.header"), "where the key lies is not the caller's business: {}", keyless.body);
    assert_eq!(w.asked(), 4);
}

#[tokio::test]
async fn a_pinned_certificate_is_the_only_one_taken() {
    let made = rcgen::generate_simple_self_signed(["proxmox".to_owned()]).unwrap();
    let print = andaime_pki::fingerprint(made.cert.der());
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let tls = rustls::ServerConfig::builder_with_provider(andaime_pki::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key.into())
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/v2", listener.local_addr().unwrap());
    let seen = Seen::default();
    let app = Router::new().fallback(service).with_state(Arc::clone(&seen));
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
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

    let mut right = world_at(&url, &format!("cert_sha256 = '{print}'"), Arc::clone(&seen)).await;
    let token = right.call("builder-01.1.1.0").await;
    assert_eq!(right.get(&token, "api/api/x").await.status, 201);

    // Another certificate, and one no authority vouches for: neither gets to see the key.
    for more in [format!("cert_sha256 = '{}'", "ab".repeat(32)), String::new()] {
        let mut wrong = world_at(&url, &more, Arc::clone(&seen)).await;
        let token = wrong.call("builder-01.1.1.0").await;
        let answer = wrong.get(&token, "api/api/x").await;
        assert_eq!(answer.refusal(), (502, "service_failed".into()));
        assert!(more.is_empty() || answer.body.contains("not the pinned"), "{}", answer.body);
        assert_eq!(wrong.uses().failed, 1);
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_key_of_the_environment_is_added_with_its_prefix() {
    let seen = Seen::default();
    let addr = serve(&seen).await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path(), &format!("http://{addr}/v2"), "");
    let section = config.services.get_mut("api").unwrap();
    section.header_file = None;
    section.header = Some("X-Api-Key".into());
    section.key_env = Some("API_KEY".into());
    section.key_prefix = Some("Bearer ".into());
    let config = config.validated().unwrap();
    andaime_pki::create_private_dir(&config.controller.data_dir).unwrap();
    let (hub, worker) = hub_with_worker(dir.path()).await;
    let env = Env::new([("API_KEY".to_owned(), SECRET.to_owned())].into());
    let services = Services::open_with(&config, &env, hub.store().clone(), QUICK).await.unwrap().unwrap();
    hub.set_services(Arc::clone(&services));
    let session = hub.attach(&worker, relays());
    let run = hub.store().new_run("mine").await.unwrap().id;
    let mut w = World { dir, hub, config, services, seen, worker, session, run, tending: None };
    let token = w.call("builder-01.1.1.0").await;
    let request = Request::builder().header("x-api-key", "mine").header("X_Api_Key", "mine");
    let answer = w.send(&w.worker, &token, "api/api/x", request, Body::empty()).await;
    assert_eq!(w.seen.lock().unwrap()[0].2["x-api-key"], format!("Bearer {SECRET}"));
    let sent = answer.json()["headers"].as_object().unwrap().clone();
    assert!(!sent.contains_key("x_api_key"), "some servers read it as the same header: {sent:?}");
    assert_eq!(sent["x-api-key"], "*".repeat("Bearer ".len() + SECRET.len()));
}

/// A release program that writes down what it was given and prints its key. It fails while a file
/// called `broken` is there.
fn release_program(dir: &Path) -> String {
    #[cfg(windows)]
    let (name, text) = (
        "release.cmd",
        format!(
            "@echo off\r\necho %PLACE% %PLACE_IDS% %SERVICE_NAME% %SERVICE_URL%>> \"{0}\\released.txt\"\r\n\
             type \"%SERVICE_HEADER_FILE%\"\r\nif exist \"{0}\\broken\" exit /b 1\r\nexit /b 0\r\n",
            dir.display()
        ),
    );
    #[cfg(unix)]
    let (name, text) = (
        "release.sh",
        format!(
            "#!/bin/sh\necho \"$PLACE $PLACE_IDS $SERVICE_NAME $SERVICE_URL\" >> '{0}/released.txt'\n\
             cat \"$SERVICE_HEADER_FILE\"\n[ ! -e '{0}/broken' ]\n",
            dir.display()
        ),
    );
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.display().to_string()
}

/// A world with these places and a release program, which works.
async fn world_with_places(ids: &[&str]) -> (World, tempfile::TempDir) {
    let scripts = tempfile::tempdir().unwrap();
    let mut more = String::new();
    for ids in ids {
        more += &format!("[[services.api.places]]\nids = '{ids}'\n");
    }
    more += &format!("[services.api.release]\ncommand = '{}'\n", release_program(scripts.path()));
    (world(&more).await, scripts)
}

fn released(scripts: &tempfile::TempDir) -> Vec<String> {
    let text = std::fs::read_to_string(scripts.path().join("released.txt")).unwrap_or_default();
    text.lines().map(|l| l.trim().to_owned()).collect()
}

#[tokio::test]
async fn a_place_is_one_calls_until_it_ends_and_is_tidied_up() {
    let (mut w, scripts) = world_with_places(&["9100-9119"]).await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    let mine = w.get(&one, "api/.place").await;
    assert_eq!(
        (mine.status, mine.json()),
        (200, json!({"place": 1, "ids": "9100-9119", "until": super::places::UNTIL}))
    );
    assert_eq!(w.get(&one, "api/.place").await.json(), mine.json(), "asked again, the same");
    let uses = w.uses();
    assert_eq!((uses.places, uses.places_taken), (1, 1));

    let none = w.get(&two, "api/.place").await;
    assert_eq!(none.refusal(), (503, "no_free_place".into()));
    assert!(none.headers.contains_key("retry-after"));
    assert_eq!(w.ask("POST", &two, "api/.place").await.refusal(), (405, "bad_method".into()));
    assert_eq!(w.ask("DELETE", &two, "api/.place").await.json(), json!({"given_back": false}), "it has none");

    // One waits while the other ends: it gets the place, tidied up.
    let (_, ()) = tokio::join!(w.get(&two, "api/.place"), w.end("builder-01.1.1.0"));
    until("the other call gets it", async || w.get(&two, "api/.place").await.status == 200).await;
    assert_eq!(w.get(&two, "api/.place").await.json(), mine.json());
    let url = w.config.services["api"].url.clone();
    assert_eq!(released(&scripts), [format!("1 9100-9119 api {url}")]);

    // Given back early, it is no longer the call's.
    assert_eq!(w.ask("DELETE", &two, "api/.place").await.json(), json!({"given_back": true}));
    until("the place is free", async || w.uses().places_taken == 0).await;
    assert_eq!(released(&scripts).len(), 2);
    assert_eq!(w.asked(), 0, "none of this is the service's business");
}

/// Seen live: three workers stood behind a wall of their own. Each new server took three minutes there to turn out
/// unreachable, and those who wrote tests for them gave up.
#[tokio::test]
async fn a_place_is_refused_where_it_cannot_be_reached() {
    let places = "[[services.api.places]]\nids = '1-9'\n";
    let mut w = world(&format!("workers = ['w-77']\n{places}")).await;
    let one = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&one, "api/.place").await.refusal(), (403, "not_from_here".into()));
    assert_eq!(w.uses().places_taken, 0);
    assert_eq!(w.get(&one, "api/api/x").await.status, 201, "the service itself is there for all");
    assert_eq!(w.services.place_workers("mine"), Some(["w-77".to_owned()].into()));
    assert_eq!(w.services.place_workers("other"), None);

    let own = w.worker.clone();
    let mut w = world(&format!("workers = ['{own}']\n{places}")).await;
    let one = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&one, "api/.place").await.status, 200);
}

#[tokio::test]
async fn a_place_that_cannot_be_tidied_up_is_not_given_out() {
    let (log, _guard) = Log::start();
    let (mut w, scripts) = world_with_places(&["9100-9119"]).await;
    let broken = scripts.path().join("broken");
    std::fs::write(&broken, "").unwrap();
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    assert_eq!(w.get(&one, "api/.place").await.status, 200);
    w.end("builder-01.1.1.0").await;
    until("it was tried often", async || released(&scripts).len() >= 5).await;
    assert_eq!(w.get(&two, "api/.place").await.refusal(), (503, "no_free_place".into()));
    let told = async |w: &World| w.hub.store().notable_events_of(vec!["service".into()], 50).await.unwrap();
    let events = told(&w).await;
    assert_eq!(events.len(), 1, "the owner hears of it once: {events:?}");
    assert!(events[0].title.contains("Place 1 of api"), "{events:?}");
    // The program printed the key.
    assert!(events[0].detail.contains("Authorization: ****"), "{events:?}");

    std::fs::remove_file(&broken).unwrap();
    until("the other call gets it", async || w.get(&two, "api/.place").await.status == 200).await;
    assert_eq!(told(&w).await.len(), 1);
    let written = w.written().await;
    assert!(!holds(&written, SECRET) && !log.text().contains(SECRET));
}

#[tokio::test]
async fn a_restart_forgets_no_place() {
    let (mut w, scripts) = world_with_places(&["9100-9119", "9120-9139"]).await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    assert_eq!(w.get(&one, "api/.place").await.json()["place"], 1);
    assert_eq!(w.get(&two, "api/.place").await.json()["place"], 2);
    w.restart().await;
    // The calls go on: their addresses hold, and so do their places.
    assert_eq!(w.get(&two, "api/.place").await.json()["place"], 2);
    assert_eq!(w.get(&one, "api/api/x").await.status, 201);
    assert_eq!(w.uses().allowed, 1);
    assert!(released(&scripts).is_empty());

    // One ends while nobody looks after the places.
    w.stop().await;
    w.end("builder-01.1.1.0").await;
    w.restart().await;
    until("its place is free", async || w.uses().places_taken == 1).await;
    assert_eq!(released(&scripts).len(), 1);
    assert_eq!(w.uses().allowed, 1, "the counts are there as well");
    assert_eq!(w.get(&two, "api/.place").await.json()["place"], 2);
}

#[tokio::test]
async fn a_worker_that_stays_away_loses_the_places_of_its_calls() {
    let (mut w, scripts) = world_with_places(&["9100-9119"]).await;
    let token = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&token, "api/.place").await.status, 200);
    w.hub.hears_nothing(100);
    tokio::time::sleep(ms(150)).await;
    assert_eq!(w.uses().places_taken, 1, "not at once: it may come back");
    until("the place is free", async || w.uses().places_taken == 0).await;
    assert_eq!(released(&scripts).len(), 1);
    // It comes back with the call still running, which must not go on in a place it lost.
    w.session = w.hub.attach(&w.worker, relays());
    assert_eq!(w.get(&token, "api/api/x").await.refusal(), (409, "place_taken_back".into()));
    assert_eq!(w.get(&token, "api/.place").await.refusal(), (409, "place_taken_back".into()));
    w.restart().await;
    assert_eq!(w.get(&token, "api/api/x").await.refusal().0, 409, "after a restart too");
    assert_eq!(w.asked(), 0);
}

#[tokio::test]
async fn a_place_waits_for_what_its_call_still_asks() {
    let (mut w, scripts) = world_with_places(&["9100-9119"]).await;
    let token = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&token, "api/.place").await.status, 200);
    // The caller hangs up on a slow request, and its call ends.
    let asked = tokio::time::timeout(ms(150), w.get(&token, "api/api/hang")).await;
    assert!(asked.is_err());
    w.end("builder-01.1.1.0").await;
    tokio::time::sleep(ms(150)).await;
    assert!(released(&scripts).is_empty(), "what is on its way could still make something in it");
    until("the place is free", async || w.uses().places_taken == 0).await;
    assert_eq!(released(&scripts).len(), 1);
}

#[tokio::test]
async fn places_without_a_program_are_free_at_once() {
    let mut w = world("[[services.api.places]]\nids = '1'\n").await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    assert_eq!(w.get(&one, "api/.place").await.status, 200);
    w.end("builder-01.1.1.0").await;
    until("the other gets it", async || w.get(&two, "api/.place").await.status == 200).await;
}

#[tokio::test]
async fn the_agents_are_told_what_they_have() {
    let w = world(
        "about = 'A test service.'\nper_minute = 60\nper_day = 2000\nat_once = 2\n\
         [[services.api.places]]\nids = '9100-9119'\n",
    )
    .await;
    let told = w.services.told("mine").unwrap();
    for part in [
        "$TEST_API_URL",
        "A test service.",
        "`GET /api/**`",
        "2 requests at once, 60 a minute and 2000 a day",
        "/.place",
        "`ids`",
        "SKIPPED",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    let short = w.services.told_short("mine").unwrap();
    assert!(short.len() < told.len() && short.contains("$TEST_API_URL") && short.contains("`POST /api/vms/*`"));
    for text in [&told, &short] {
        assert!(!text.contains("127.0.0.1") && !text.contains(SECRET) && !text.contains("api.header"), "{text}");
    }
    assert!(w.services.told("theirs").is_none() && w.services.told_short("theirs").is_none());
}

/// Each agent wrote its own program to make a machine, and each made the same mistakes.
#[tokio::test]
async fn a_ready_program_is_handed_to_whoever_asks() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("machine.py");
    std::fs::write(&file, "def make(): ...\n").unwrap();
    let mut w = world(&format!("helper = '{}'\n", file.display())).await;
    let one = w.call("builder-01.1.1.0").await;
    let got = w.get(&one, "api/.helper").await;
    assert_eq!((got.status, got.body.as_str()), (200, "def make(): ...\n"));
    std::fs::write(&file, "def make(): pass\n").unwrap();
    assert_eq!(w.get(&one, "api/.helper").await.body, "def make(): pass\n", "as it is now");
    assert_eq!(w.asked(), 0, "none of this is the service's business");
    assert!(w.services.told("mine").unwrap().contains("$TEST_API_URL/.helper"));
    assert!(w.services.with_places("mine").is_empty());
    std::fs::remove_file(&file).unwrap();
    assert_eq!(w.get(&one, "api/.helper").await.refusal(), (503, "try_again".into()));

    let (mut w, _scripts) = world_with_places(&["9100-9119"]).await;
    let one = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&one, "api/.helper").await.refusal(), (404, "no_helper".into()));
    assert!(!w.services.told("mine").unwrap().contains(".helper"));
    assert_eq!(w.services.with_places("mine"), ["TEST_API_URL"]);
    assert!(w.services.with_places("theirs").is_empty());
}

#[tokio::test]
async fn a_configuration_without_services_costs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_with_worker(dir.path()).await;
    let config = toml::from_str::<Config>(&format!("[controller]\ndata_dir = '{}'\n", dir.path().display())).unwrap();
    let services = Services::open(&config, &Env::default(), hub.store().clone()).await.unwrap();
    assert!(services.is_none());
    assert!(!dir.path().join(SERVICES_KEY_FILE).exists(), "no key is made for nobody");
}
