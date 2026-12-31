//! The limit against pretend sites on this machine: `a.test` and `b.test` are both one small server, which
//! writes down what it is asked and when.

use super::*;
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::io;
use std::io::Write as _;
use std::net::IpAddr;
use std::time::Instant;
use tokio::net::TcpListener;

mod agents;
mod allowed;
mod refusals;
mod saves;
mod stored;
mod turns;
mod written;

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// What a second of the owner's lasts here.
const SECOND: Duration = ms(200);
/// Long enough for every turn these tests wait for.
const PATIENCE: Duration = ms(30_000);
const AGENT: &str = "TableBot/1.0 (+https://example.org/about)";

/// The names of the pretend sites.
#[derive(Debug)]
struct Pretend;

#[async_trait]
impl Resolve for Pretend {
    async fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        match host {
            "a.test" | "b.test" | "closed.test" => Ok(vec![IpAddr::from([127, 0, 0, 1])]),
            _ => Err(io::Error::new(io::ErrorKind::NotFound, "no such name")),
        }
    }
}

/// A request as the server saw it.
#[derive(Clone, Debug)]
struct Asked {
    host: String,
    target: String,
    headers: HeaderMap,
    from: Instant,
    to: Instant,
}

#[derive(Clone, Default)]
struct Sites {
    asked: Arc<Mutex<Vec<Asked>>>,
    /// The `robots.txt` of both; none: they have none.
    robots: Arc<Mutex<Option<String>>>,
    /// The status its `robots.txt` answers with; `None` means 200 when `robots` is set.
    robots_status: Arc<Mutex<Option<StatusCode>>>,
    /// Where its `robots.txt` says to look again, when it redirects.
    robots_location: Arc<Mutex<Option<String>>>,
}

async fn site(State(sites): State<Sites>, request: Request) -> Response {
    let from = Instant::now();
    let target = request.uri().path_and_query().map(ToString::to_string).unwrap_or_default();
    let host = request.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default().to_owned();
    let headers = request.headers().clone();
    tokio::time::sleep(ms(30)).await;
    let response = match target.as_str() {
        "/robots.txt" => {
            let text = sites.robots.lock().unwrap().clone();
            let status = sites.robots_status.lock().unwrap().unwrap_or(StatusCode::OK);
            let location = sites.robots_location.lock().unwrap().clone();
            let mut response = match text {
                Some(text) => (status, text).into_response(),
                None if status == StatusCode::OK => StatusCode::NOT_FOUND.into_response(),
                None => status.into_response(),
            };
            if let Some(location) = location
                && let Ok(value) = HeaderValue::from_str(&location)
            {
                response.headers_mut().insert(header::LOCATION, value);
            }
            response
        }
        "/busy" => (StatusCode::TOO_MANY_REQUESTS, "slow down").into_response(),
        "/forbidden" => (StatusCode::FORBIDDEN, "no").into_response(),
        "/check" => {
            (StatusCode::SERVICE_UNAVAILABLE, "<title>Just a moment</title><div class=h-captcha>").into_response()
        }
        "/check-as-a-page" => {
            axum::response::Html("<title>Just a moment...</title><div class=h-captcha>").into_response()
        }
        "/members" => (StatusCode::UNAUTHORIZED, "who are you?").into_response(),
        "/to-login" => (StatusCode::FOUND, [(header::LOCATION, "/login?back=%2F")]).into_response(),
        "/form" => axum::response::Html("<title>Log in</title><input type=password>").into_response(),
        "/gone" => (StatusCode::NOT_FOUND, "nothing here").into_response(),
        "/data.pdf" => ([(header::CONTENT_TYPE, "application/pdf")], "%PDF").into_response(),
        "/untyped" => Response::new(Body::from("what am I?")),
        "/fw.bin" => ([(header::CONTENT_TYPE, "text/plain")], &b"\x27\x05\x19\x56\0\0"[..]).into_response(),
        "/endless.zip" => {
            let zip = [(header::CONTENT_TYPE, "application/zip")];
            (zip, Body::from_stream(futures::stream::pending::<io::Result<Vec<u8>>>())).into_response()
        }
        "/broken" => (StatusCode::INTERNAL_SERVER_ERROR, "oh").into_response(),
        "/later" => (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "1")], "soon").into_response(),
        "/moved" => (StatusCode::FOUND, [(header::LOCATION, "/page?of=moved")]).into_response(),
        "/away" => (StatusCode::FOUND, [(header::LOCATION, "http://elsewhere.test/")]).into_response(),
        "/hang" => std::future::pending().await,
        "/packed" => {
            let mut packer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            packer.write_all(b"unpacked").unwrap();
            let gzip = [(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"))];
            (gzip, packer.finish().unwrap()).into_response()
        }
        _ => ([(header::CONTENT_TYPE, "text/plain")], format!("this is {target}")).into_response(),
    };
    sites.asked.lock().unwrap().push(Asked { host, target, headers, from, to: Instant::now() });
    response
}

struct World {
    dir: tempfile::TempDir,
    store: Store,
    sites: Sites,
    port: u16,
    section: ReadingSection,
    reader: Arc<Reader>,
}

/// Tests only: holds a save after it has taken its snapshot, until a test lets it write. A save that finds
/// the gate open goes on at once.
pub(super) struct SaveGate {
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    /// One to let each waiting save go on, in the order they reached the gate.
    waiting: Vec<tokio::sync::oneshot::Sender<()>>,
    /// Whether the gate is open for good.
    open: bool,
}

impl SaveGate {
    fn new() -> Self {
        Self { state: Mutex::new(GateState::default()) }
    }

    /// A save waits here, after its snapshot and before its write, while the gate is shut.
    pub(super) async fn pass(&self) {
        let waiting = {
            let mut state = lock(&self.state);
            if state.open {
                None
            } else {
                let (go, waiting) = tokio::sync::oneshot::channel();
                state.waiting.push(go);
                Some(waiting)
            }
        };
        if let Some(waiting) = waiting {
            let _ = waiting.await;
        }
    }

    /// How many saves wait here now.
    fn waiting(&self) -> usize {
        lock(&self.state).waiting.len()
    }

    /// Lets the save that waits at `at` go on, and forgets it.
    fn let_go(&self, at: usize) {
        let go = {
            let mut state = lock(&self.state);
            if at < state.waiting.len() { Some(state.waiting.remove(at)) } else { None }
        };
        if let Some(go) = go {
            let _ = go.send(());
        }
    }

    /// Opens the gate: every waiting save goes on, and later saves do not wait.
    fn open(&self) {
        let waiting = {
            let mut state = lock(&self.state);
            state.open = true;
            std::mem::take(&mut state.waiting)
        };
        for go in waiting {
            let _ = go.send(());
        }
    }
}

fn how() -> How {
    How { connect: ms(2000), answer: ms(600), second: SECOND, private: true, resolver: Arc::new(Pretend) }
}

async fn reader(dir: &Path, store: &Store, section: &ReadingSection) -> Arc<Reader> {
    let sections = BTreeMap::from([("tables".to_owned(), section.clone())]);
    let limit = settings::checked(&sections).unwrap().remove(0);
    Arc::new(Reader::open(limit, dir, store.clone(), how(), &Turns::default()).await.unwrap())
}

/// Two projects, `one` and `two`, that read `a.test`, `b.test` and `closed.test` under one limit.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("t.db")).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let sites = Sites::default();
    let app = Router::new().fallback(site).with_state(sites.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let section = ReadingSection {
        projects: vec!["one".into(), "two".into()],
        user_agent: AGENT.into(),
        ..ReadingSection::default()
    };
    let reader = reader(dir.path(), &store, &section).await;
    let world = World { dir, store, sites, port, section, reader };
    world.allow();
    world
}

fn who(project: &str) -> Who {
    Who { project: project.into(), by: format!("{project}-01") }
}

impl World {
    fn allow(&self) {
        let sites = ["a.test", "b.test"].map(|s| format!("{s}:{}", self.port));
        let sites = [sites.as_slice(), &["closed.test:1".to_owned()]].concat();
        for project in ["one", "two"] {
            self.reader.allow(project, &sites);
        }
    }

    /// Holds every save of this reader after its snapshot, until the gate lets it go.
    fn hold_saves(&self) -> Arc<SaveGate> {
        let gate = Arc::new(SaveGate::new());
        *lock(&self.reader.save_gate) = Some(Arc::clone(&gate));
        gate
    }

    /// As when the controller stops and starts, with this in its configuration.
    async fn restart(&mut self) {
        self.reader.save().await;
        self.reader = reader(self.dir.path(), &self.store, &self.section).await;
        self.allow();
    }

    fn url(&self, host: &str, path: &str) -> Url {
        Url::parse(&format!("http://{host}:{}{path}", self.port)).unwrap()
    }

    async fn read(&self, project: &str, host: &str, path: &str) -> Result<Read, No> {
        self.reader.read(&self.url(host, path), &who(project), PATIENCE).await
    }

    fn asked(&self) -> Vec<Asked> {
        self.sites.asked.lock().unwrap().clone()
    }

    /// The pages `host` was asked for, in order, its `robots.txt` left out.
    fn pages(&self, host: &str) -> Vec<String> {
        let asked = self.asked().into_iter().filter(|a| a.host == host && a.target != "/robots.txt");
        asked.map(|a| a.target).collect()
    }

    fn of(&self, host: &str) -> SiteRecord {
        self.reader.record().sites.into_iter().find(|s| s.host == host).unwrap()
    }

    /// Makes both pretend sites answer `/robots.txt` with `status` and `text`.
    fn set_robots(&self, status: u16, text: &str) {
        *self.sites.robots.lock().unwrap() = Some(text.to_owned());
        *self.sites.robots_status.lock().unwrap() = Some(StatusCode::from_u16(status).unwrap());
    }
}

fn text(read: &Read) -> String {
    String::from_utf8_lossy(&read.page.body).into_owned()
}

/// Why nothing more goes to a site.
fn stopped(got: Result<Read, No>) -> String {
    match got {
        Err(No::Stopped { stop, .. }) => stop.why,
        other => panic!("not stopped: {other:?}"),
    }
}

/// Fails unless the requests in `asked` came one after the other, with `pause` from one to the next.
fn one_by_one(asked: &[Asked], pause: Duration) {
    for pair in asked.windows(2) {
        let [before, next] = pair else { panic!("two of them") };
        assert!(next.from >= before.to, "{} began before {} had its answer", next.target, before.target);
        // The server's clock, not the one the pause is kept by: a request may be on its way a little longer.
        let between = next.from - before.from;
        assert!(between + ms(40) >= pause, "{between:?} from {} to {}", before.target, next.target);
    }
}

/// The limit with every rule a careful owner may set.
async fn strict_world(pages: u32) -> World {
    let mut world = world().await;
    world.section.pages_per_site = Some(pages);
    world.section.web_pages_only = true;
    world.section.refusals_are_final = true;
    world.restart().await;
    world
}
