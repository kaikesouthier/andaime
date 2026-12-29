//! The go-between with a real store and hub, and a service that repeats all it is sent. The way
//! from a worker's relay to here is in `tests/services/`.

mod given_places;
mod limits;
mod requests;
mod told;

use super::*;
use crate::hub::Hub;
use crate::hub::testing::hub_with_worker;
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
