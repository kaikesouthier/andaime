//! The limit against pretend sites on this machine: `a.test` and `b.test` are both one small server, which
//! writes down what it is asked and when.

use super::*;
use crate::hub::testing::hub_with_worker;
use crate::services::{Services, Times};
use andaime_core::ToolOutput;
use andaime_proto::{Capabilities, ControllerMsg, SERVICE_PATH, ServiceVar};
use andaime_store::NewExec;
use andaime_tools::{Fetched, OutputLimits, read_page};
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use std::io;
use std::time::Instant;
use tokio::net::TcpListener;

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
}

async fn site(State(sites): State<Sites>, request: Request) -> Response {
    let from = Instant::now();
    let target = request.uri().path_and_query().map(ToString::to_string).unwrap_or_default();
    let host = request.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default().to_owned();
    let headers = request.headers().clone();
    tokio::time::sleep(ms(30)).await;
    let response = match target.as_str() {
        "/robots.txt" => sites.robots.lock().unwrap().clone().ok_or(StatusCode::NOT_FOUND).into_response(),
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

#[tokio::test]
async fn a_site_is_asked_one_page_at_a_time_with_a_pause_whoever_asks() {
    let world = world().await;
    let paths: Vec<String> = (0..6).map(|n| format!("/{n}")).collect();
    let mut reads = Vec::new();
    for (n, path) in paths.iter().enumerate() {
        let (reader, url) = (Arc::clone(&world.reader), world.url("a.test", path));
        let asks = who(if n % 2 == 0 { "one" } else { "two" });
        reads.push(tokio::spawn({
            let url = url.clone();
            async move { reader.read(&url, &asks, PATIENCE).await }
        }));
        // The next one comes once this one has its place.
        while !lock(&world.reader.asked).contains_key(url.as_str()) && !world.pages("a.test").contains(path) {
            tokio::time::sleep(ms(1)).await;
        }
    }
    for (n, got) in futures::future::join_all(reads).await.into_iter().enumerate() {
        assert_eq!(text(&got.unwrap().unwrap()), format!("this is /{n}"));
    }
    let asked = world.asked();
    assert_eq!(asked[0].target, "/robots.txt");
    assert_eq!(world.pages("a.test"), paths);
    one_by_one(&asked, SECOND);
    let site = world.of("a.test");
    assert_eq!((site.sent, site.from_store, site.waiting, site.failed), (7, 0, 0, 0));
}

#[tokio::test]
async fn one_site_does_not_wait_for_another() {
    let world = world().await;
    let began = Instant::now();
    let both = futures::future::join(world.read("one", "a.test", "/1"), world.read("one", "b.test", "/1"));
    let (a, b) = both.await;
    assert!(a.is_ok() && b.is_ok());
    let asked = world.asked();
    let first = |host: &str| asked.iter().find(|a| a.host == host).unwrap().from - began;
    assert!(first("a.test") < SECOND && first("b.test") < SECOND, "{asked:?}");
}

#[tokio::test]
async fn a_page_is_fetched_once_and_given_to_every_project() {
    let mut world = world().await;
    let (a, b) = futures::future::join(world.read("one", "a.test", "/p"), world.read("two", "a.test", "/p")).await;
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!((text(&a), a.from_store != b.from_store), (text(&b), true), "one of them fetched it");
    assert!(world.read("two", "a.test", "/p#part").await.unwrap().from_store);
    world.restart().await;
    assert!(world.read("one", "a.test", "/p").await.unwrap().from_store);
    assert_eq!(world.pages("a.test"), ["/p"]);
    let site = world.of("a.test");
    assert_eq!((site.sent, site.from_store), (2, 3));

    // What may be another the next time is not kept.
    for _ in 0..2 {
        assert_eq!(world.read("one", "a.test", "/broken").await.unwrap().page.said.status, 500);
    }
    assert_eq!(world.pages("a.test"), ["/p", "/broken", "/broken"]);
}

#[tokio::test]
async fn a_site_that_refuses_is_left_alone_until_it_is_released() {
    for (path, says) in [("/busy", "429"), ("/forbidden", "403"), ("/check", "bot check")] {
        let mut world = world().await;
        world.read("one", "a.test", "/kept").await.unwrap();
        // The one that is refused, and others that wait behind it.
        let refused = world.read("one", "a.test", path);
        let behind = async {
            tokio::time::sleep(ms(20)).await;
            world.read("two", "a.test", "/behind").await
        };
        let (refused, behind) = futures::future::join(refused, behind).await;
        assert!(stopped(refused).contains(says));
        assert!(stopped(behind).contains(says), "for both projects");
        world.restart().await;
        stopped(world.read("two", "a.test", "/more").await);
        assert!(world.read("two", "a.test", "/kept").await.unwrap().from_store, "what was read stays");
        assert!(world.read("two", "b.test", "/other").await.is_ok(), "the other sites go on");
        assert_eq!(world.pages("a.test"), ["/kept", path]);
        let site = world.of("a.test");
        assert_eq!((site.refused, site.held_back), (1, 2));
        assert!(site.stopped.unwrap().url.ends_with(path));

        assert_eq!(world.reader.release(Some("b.test"), None).await.again, ["b.test"]);
        stopped(world.read("two", "a.test", "/more").await);
        assert_eq!(world.reader.release(None, Some(3)).await.again, ["a.test"]);
        world.restart().await;
        assert!((world.of("a.test").every_secs - 0.6).abs() < 1e-9, "the owner's three seconds");
        world.read("two", "a.test", "/more").await.unwrap();
        world.read("two", "a.test", "/again").await.unwrap();
        let last: Vec<Asked> = world.asked().into_iter().filter(|a| a.host == "a.test").rev().take(2).collect();
        assert!(last[0].from - last[1].from + ms(40) >= SECOND * 3);
        assert_eq!(world.of("a.test").stopped, None);
    }
}

#[tokio::test]
async fn a_site_that_cannot_be_reached_is_left_alone() {
    let world = world().await;
    let url = Url::parse("http://closed.test:1/page").unwrap();
    // Some systems try a closed port for two seconds before they say so.
    let sections = BTreeMap::from([("patient".to_owned(), world.section.clone())]);
    let limit = settings::checked(&sections).unwrap().remove(0);
    let patient = How { connect: ms(8000), answer: ms(20_000), ..how() };
    let world = World {
        reader: Arc::new(
            Reader::open(limit, world.dir.path(), world.store.clone(), patient, &Turns::default()).await.unwrap(),
        ),
        ..world
    };
    world.allow();
    let one = who("one");
    let read = || world.reader.read(&url, &one, PATIENCE);
    assert!(stopped(read().await).starts_with("it does not connect"));
    stopped(read().await);
    let site = world.of("closed.test");
    assert_eq!((site.sent, site.refused, site.held_back), (1, 1, 1));
}

#[tokio::test]
async fn a_site_that_answers_nothing_three_times_is_left_alone() {
    let world = world().await;
    for _ in 0..2 {
        let no = world.read("one", "a.test", "/hang").await.unwrap_err();
        assert_eq!(no.code(), "no_answer", "{no:?}");
    }
    assert!(world.read("one", "a.test", "/page").await.is_ok());
    for _ in 0..2 {
        assert_eq!(world.read("one", "a.test", "/hang").await.unwrap_err().code(), "no_answer");
    }
    assert!(stopped(world.read("one", "a.test", "/hang").await).starts_with("3 requests in a row"));
    assert_eq!(world.of("a.test").failed, 5);
}

#[tokio::test]
async fn a_site_that_asks_for_a_pause_gets_it() {
    let world = world().await;
    assert_eq!(world.read("one", "a.test", "/later").await.unwrap().page.said.status, 503);
    world.read("one", "a.test", "/page").await.unwrap();
    let asked = world.asked();
    let [.., later, page] = asked.as_slice() else { panic!("{asked:?}") };
    assert!(page.from - later.from >= ms(1000), "a second as the site means it");
}

#[tokio::test]
async fn what_a_robots_txt_asks_for_is_kept_to() {
    let mut world = world().await;
    let robots = "User-agent: *\nDisallow: /search\nCrawl-delay: 2\n\nUser-agent: OtherBot\nDisallow: /\n";
    *world.sites.robots.lock().unwrap() = Some(robots.into());
    for _ in 0..2 {
        let no = world.read("one", "a.test", "/search?q=x").await.unwrap_err();
        assert_eq!(no, No::Robots { host: "a.test".into(), path: "/search?q=x".into() });
    }
    assert_eq!(world.pages("a.test"), Vec::<String>::new(), "it was never asked for");
    world.read("one", "a.test", "/1").await.unwrap();
    world.restart().await;
    world.read("two", "a.test", "/2").await.unwrap();
    let asked = world.asked();
    assert_eq!(asked.iter().filter(|a| a.target == "/robots.txt").count(), 1);
    one_by_one(&asked, SECOND * 2);
    let site = world.of("a.test");
    assert_eq!((site.robots, site.crawl_delay_secs), (2, Some(2.0)));
}

#[tokio::test]
async fn a_shorter_delay_of_the_site_does_not_shorten_the_owners() {
    let mut world = world().await;
    world.section.hosts.insert("a.test".into(), 3);
    world.restart().await;
    *world.sites.robots.lock().unwrap() = Some("User-agent: TableBot\nCrawl-delay: 1\n".into());
    world.read("one", "a.test", "/1").await.unwrap();
    world.read("one", "a.test", "/2").await.unwrap();
    one_by_one(&world.asked(), SECOND * 3);
}

#[tokio::test]
async fn every_request_carries_the_one_name_and_nothing_of_who_asked() {
    let world = world().await;
    world.read("one", "a.test", "/1").await.unwrap();
    world.read("two", "a.test", "/packed").await.unwrap();
    for asked in world.asked() {
        assert_eq!(asked.headers[header::USER_AGENT], AGENT, "{}", asked.target);
        let mut names: Vec<&str> = asked.headers.keys().map(header::HeaderName::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["accept", "accept-encoding", "host", "user-agent"]);
    }
    let packed = world.read("one", "a.test", "/packed").await.unwrap();
    assert_eq!((text(&packed).as_str(), packed.from_store), ("unpacked", true));
}

#[tokio::test]
async fn only_the_sites_of_the_project_are_asked() {
    let world = world().await;
    let no = world.read("one", "elsewhere.test", "/").await.unwrap_err();
    assert_eq!(no.code(), "not_on_the_list");
    assert!(no.told().contains("a.test"), "{}", no.told());
    assert_eq!(world.read("three", "a.test", "/").await.unwrap_err(), No::NotYet);
    world.reader.allow("three", &[]);
    assert_eq!(world.read("three", "a.test", "/").await.unwrap_err().code(), "not_on_the_list");
    let file = Url::parse("file:///etc/passwd").unwrap();
    assert_eq!(world.reader.read(&file, &who("one"), PATIENCE).await.unwrap_err().code(), "bad_address");
    assert!(world.asked().is_empty());
    assert_eq!(
        world.reader.record().not_listed,
        BTreeMap::from([("a.test".to_owned(), 1), ("elsewhere.test".to_owned(), 1)])
    );
}

#[tokio::test]
async fn a_name_that_leads_into_our_own_network_is_not_followed() {
    let world = world().await;
    let sections = BTreeMap::from([("open".to_owned(), world.section.clone())]);
    let limit = settings::checked(&sections).unwrap().remove(0);
    let strict = How { private: false, ..how() };
    let reader = Reader::open(limit, world.dir.path(), world.store.clone(), strict, &Turns::default()).await;
    let reader = Arc::new(reader.unwrap());
    reader.allow("one", &[format!("a.test:{}", world.port)]);
    let got = reader.read(&world.url("a.test", "/1"), &who("one"), PATIENCE).await;
    assert!(got.is_err(), "{got:?}");
    assert!(world.asked().is_empty());
}

#[tokio::test]
async fn who_does_not_wait_finds_the_page_later() {
    let world = world().await;
    world.read("one", "a.test", "/1").await.unwrap();
    let url = world.url("a.test", "/2");
    let no = world.reader.read(&url, &who("one"), ms(1)).await.unwrap_err();
    assert!(matches!(no, No::Waiting { before: 0, .. }), "{no:?}");
    assert!(no.only_waits());
    let began = Instant::now();
    while world.pages("a.test").len() < 2 {
        assert!(began.elapsed() < PATIENCE);
        tokio::time::sleep(ms(20)).await;
    }
    tokio::time::sleep(ms(100)).await;
    assert!(world.read("two", "a.test", "/2").await.unwrap().from_store);
    assert_eq!(world.pages("a.test"), ["/1", "/2"]);
}

#[tokio::test]
async fn each_request_is_written_down() {
    let world = world().await;
    world.read("one", "a.test", "/page?x=1").await.unwrap();
    world.read("two", "a.test", "/page?x=1").await.unwrap();
    stopped(world.read("two", "a.test", "/busy").await);
    let log = String::from_utf8(world.reader.requests().await.unwrap()).unwrap();
    let lines: Vec<Vec<&str>> = log.lines().map(|l| l.split('\t').collect()).collect();
    let short: Vec<(&str, &str, &str, &str)> = lines.iter().map(|l| (l[1], l[2], l[5], l[6])).collect();
    let expected =
        [("a.test", "404", "one", "one-01"), ("a.test", "200", "one", "one-01"), ("a.test", "429", "two", "two-01")];
    assert_eq!(short, expected, "{log}");
    assert_eq!(lines[1][3], "this is /page?x=1".len().to_string());
    assert!(lines[1][7].ends_with("/page?x=1"));
    assert!(lines[0][0].len() == "2026-12-28 00:31:05.250".len() && lines[0][0].starts_with("20"));
}

#[tokio::test]
async fn a_page_that_nobody_got_to_see_is_told_from_one_that_was_read() {
    let world = world().await;
    world.read("one", "a.test", "/page?x=1").await.unwrap();
    stopped(world.read("one", "b.test", "/busy").await);
    let page = |host: &str, path: &str| world.url(host, path).to_string();
    let named =
        [page("a.test", "/page?x=1#row-7"), page("b.test", "/busy"), page("a.test", "/other"), "http://".into()];
    let never = world.reader.never_opened(named.to_vec()).await.unwrap();
    assert_eq!(never, named[1..], "one was refused, one nobody asked for, and one is no address");
    std::fs::remove_file(&world.reader.log).unwrap();
    let never = world.reader.never_opened(named[..1].to_vec()).await.unwrap();
    assert!(never.is_empty(), "it is in the store still");
}

/// `web_fetch` with `args` as an agent of `one` gives it.
async fn web_fetch(world: &World, args: serde_json::Value) -> ToolOutput {
    let get = |url: Url| async move {
        match world.reader.read(&url, &who("one"), PATIENCE).await {
            Ok(read) => {
                let headers = [("content-type", read.page.said.content_type), ("location", read.page.said.location)];
                let headers = headers.into_iter().filter_map(|(n, v)| Some((n.to_owned(), v?))).collect();
                Ok(Fetched { status: read.page.said.status, headers, body: read.page.body.to_vec() })
            }
            Err(no) => Err(ToolOutput::error(no.told())),
        }
    };
    read_page(args, &OutputLimits::default(), get).await
}

#[tokio::test]
async fn web_fetch_follows_a_page_that_moved_with_a_turn_for_each_step() {
    let world = world().await;
    let read = |path: &str| json!({"url": world.url("a.test", path).as_str()});
    let page = web_fetch(&world, read("/moved")).await;
    assert!(!page.is_error && page.content.contains("this is /page?of=moved"), "{page:?}");
    one_by_one(&world.asked(), SECOND);
    let away = web_fetch(&world, read("/away")).await;
    assert!(away.is_error && away.content.contains("elsewhere.test is not one of the sites"), "{away:?}");
    let gone = web_fetch(&world, json!({"url": "a.test/page"})).await;
    assert!(gone.is_error, "{gone:?}");
}

/// What a command of `project` on a worker gets for `rest` behind the address of its call.
async fn command(
    services: &Arc<Services>,
    worker: &str,
    token: &str,
    method: &str,
    rest: &str,
) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder().method(method).uri(format!("{SERVICE_PATH}/{token}/{rest}"));
    let response = services.answer(worker, request.body(Body::empty()).unwrap()).await;
    let (head, body) = response.into_parts();
    let body = to_bytes(body, 1 << 20).await.unwrap();
    (head.status, head.headers, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn a_command_reads_pages_behind_the_address_of_its_call() {
    let world = world().await;
    let text = format!(
        "[controller]\ndata_dir = '{}'\n[reading.tables]\nprojects = ['one', 'two']\nuser_agent = '{AGENT}'\n",
        world.dir.path().join("data").display()
    );
    let config = toml::from_str::<Config>(&text).unwrap().validated().unwrap();
    andaime_pki::create_private_dir(&config.controller.data_dir).unwrap();
    let hubs = tempfile::tempdir().unwrap();
    let (hub, worker) = hub_with_worker(hubs.path()).await;
    let store = hub.store().clone();
    let env = crate::config::Env::default();
    let services = Services::open_reading(&config, &env, store, Times::default(), &how()).await.unwrap().unwrap();
    hub.set_services(Arc::clone(&services));
    let mut session = hub.attach(&worker, Capabilities { services: true, ..Capabilities::default() });
    services.reading().of("one").unwrap().allow("one", &[format!("a.test:{}", world.port)]);
    let mut call = async |project: &str, id: &str| {
        let run = hub.store().new_run(project).await.unwrap().id;
        let new = NewExec {
            id: Some(id.to_owned()),
            worker_id: worker.clone(),
            tool: "shell".into(),
            input: json!({"command": "sh ci.sh"}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "gate".into(),
        };
        hub.exec_of(Some(run), new, None).await.unwrap();
        loop {
            let next = tokio::time::timeout(PATIENCE, session.recv()).await.unwrap().unwrap();
            if let ControllerMsg::Exec { services, .. } = next {
                return services;
            }
        }
    };
    let given = call("one", "c-1").await.unwrap();
    assert_eq!(given.vars, [ServiceVar { env: PAGES_ENV.into(), service: PAGES.into() }]);
    let ask = |method: &'static str, rest: String| {
        let (services, worker, token) = (&services, &worker, given.token.clone());
        async move { command(services, worker, &token, method, &rest).await }
    };
    let site = format!("http://a.test:{}", world.port);
    let (status, headers, body) = ask("GET", format!("pages/{site}/page?x=1&y=%2F")).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "this is /page?x=1&y=%2F"));
    assert_eq!(
        (&headers[header::CONTENT_TYPE], &headers["x-andaime-page"]),
        (&"text/plain".parse().unwrap(), &"from the site".parse().unwrap())
    );
    let (_, headers, body) = ask("HEAD", format!("pages/{}/page?x=1&y=%2F", site.replace("//", "/"))).await;
    assert_eq!((body.as_str(), &headers["x-andaime-page"]), ("", &"from the store".parse().unwrap()));
    let (status, headers, _) = ask("GET", format!("pages/{site}/moved")).await;
    let moved = headers[header::LOCATION].to_str().unwrap().to_owned();
    assert_eq!((status, moved), (StatusCode::FOUND, format!("/{}/pages/{site}/page?of=moved", given.token)));

    let refused = |(status, _, body): (StatusCode, HeaderMap, String)| {
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        (status.as_u16(), body["code"].as_str().unwrap().to_owned())
    };
    assert_eq!(refused(ask("POST", format!("pages/{site}/page")).await), (405, "only_reads".into()));
    assert_eq!(refused(ask("GET", "pages/page".into()).await), (400, "no_address".into()));
    assert_eq!(refused(ask("GET", "pages/http://b.test/".into()).await), (403, "not_on_the_list".into()));
    assert_eq!(refused(ask("GET", format!("pages/{site}/busy")).await), (403, "refused_by_the_site".into()));
    assert_eq!(refused(ask("GET", format!("pages/{site}/more")).await), (403, "refused_by_the_site".into()));
    assert_eq!(world.pages("a.test"), ["/page?x=1&y=%2F", "/moved", "/busy"]);
    let log = services.reading().of("two").unwrap().requests().await.unwrap();
    assert!(String::from_utf8(log).unwrap().contains("\tone\tgate\t"));

    assert!(call("other", "c-2").await.is_none(), "a project under no limit has no such address");
}

#[tokio::test]
async fn agents_are_told_how_pages_are_read() {
    let world = world().await;
    for told in [world.reader.told("one"), world.reader.told_short("one")] {
        assert!(told.contains("a.test") && told.contains("$PAGES_URL/https://example.org/page"), "{told}");
    }
    assert!(world.reader.told("three").contains("may read: none."));
    let stop = Stop {
        at: 1_798_416_665_250,
        why: "it answered 429 (too many requests)".into(),
        url: "https://a.test/x".into(),
        refused: true,
    };
    let told = No::Stopped { host: "a.test".into(), stop: stop.clone(), for_good: false }.told();
    assert!(told.starts_with("refused by the site: a.test is left alone since 2026-12-28 00:11:05 UTC"), "{told}");
    assert!(told.contains("until the owner releases it"), "{told}");
    let told = No::Stopped { host: "a.test".into(), stop, for_good: true }.told();
    assert!(told.contains("Nothing more goes to it, for good."), "{told}");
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

#[tokio::test]
async fn a_site_is_asked_for_so_many_pages_and_no_more_whoever_asks() {
    let mut world = strict_world(4).await;
    // Both at once, for more than there are.
    let reads = (0..6).map(|n| {
        let project = if n % 2 == 0 { "one" } else { "two" };
        let url = world.url("a.test", &format!("/{n}"));
        let reader = Arc::clone(&world.reader);
        async move { reader.read(&url, &who(project), PATIENCE).await }
    });
    let got = futures::future::join_all(reads).await;
    let spent = No::Spent { host: "a.test".into(), most: 4 };
    assert_eq!(got.iter().filter(|got| got.as_ref().is_err_and(|no| *no == spent)).count(), 2, "{got:?}");
    let pages = world.pages("a.test");
    assert_eq!(pages.len(), 4, "its robots.txt is none of them");
    let site = world.of("a.test");
    assert_eq!((site.pages, site.sent, site.held_back), (Some(4), 5, 2));

    // Neither a new start nor a release makes it more, and what was read is still there.
    world.restart().await;
    world.reader.release(Some("a.test"), None).await;
    assert_eq!(world.read("one", "a.test", "/more").await.unwrap_err(), spent);
    assert!(world.read("two", "a.test", &pages[0]).await.unwrap().from_store);
    assert_eq!(world.pages("a.test").len(), 4);
    assert!(spent.told().contains("it was asked for 4") && spent.code() == "no_pages_left");
    assert!(world.read("one", "b.test", "/1").await.is_ok(), "each site has its own");
}

#[tokio::test]
async fn a_page_that_leads_on_or_is_not_there_counts_once() {
    let mut world = strict_world(3).await;
    for _ in 0..2 {
        assert_eq!(world.read("one", "a.test", "/moved").await.unwrap().page.said.status, 302);
        assert_eq!(world.read("two", "a.test", "/gone").await.unwrap().page.said.status, 404);
        world.restart().await;
    }
    assert_eq!((world.pages("a.test"), world.of("a.test").pages), (vec!["/moved".into(), "/gone".into()], Some(2)));
    // One that broke counts as well, and is asked for again only while there are any left.
    assert_eq!(world.read("one", "a.test", "/broken").await.unwrap().page.said.status, 500);
    assert_eq!(world.read("one", "a.test", "/broken").await.unwrap_err().code(), "no_pages_left");
}

#[tokio::test]
async fn nothing_but_web_pages_is_passed_on() {
    let mut world = strict_world(20).await;
    for _ in 0..2 {
        for (path, is) in [("/data.pdf", "`application/pdf`"), ("/untyped", "without a type"), ("/fw.bin", "no text")] {
            let no = world.read("one", "a.test", path).await.unwrap_err();
            assert!(no.code() == "not_a_web_page" && no.told().contains(is), "{no:?}");
        }
        world.restart().await;
    }
    assert_eq!(world.pages("a.test"), ["/data.pdf", "/untyped", "/fw.bin"], "each once");
    assert_eq!(text(&world.read("one", "a.test", "/page").await.unwrap()), "this is /page");
    let accepts = |a: &Asked| a.headers[header::ACCEPT].to_str().unwrap().contains("*/*");
    let asked = world.asked();
    assert!(asked.iter().all(|a| accepts(a) == (a.target == "/robots.txt")), "{asked:?}");
    let log = String::from_utf8(world.reader.requests().await.unwrap()).unwrap();
    let dropped = log.lines().find(|line| line.ends_with("/data.pdf")).unwrap();
    assert!(dropped.contains("\t200 dropped: `application/pdf`\t0\t"), "{dropped}");

    // Without the rule they are pages like any other, and one that was dropped is fetched after all.
    world.section.web_pages_only = false;
    world.restart().await;
    assert_eq!(text(&world.read("one", "a.test", "/data.pdf").await.unwrap()), "%PDF");
}

#[tokio::test]
async fn a_file_that_is_no_web_page_is_not_read_to_its_end() {
    let world = strict_world(20).await;
    // It would go on for ever: the headers are enough.
    let no = world.read("one", "a.test", "/endless.zip").await.unwrap_err();
    assert_eq!(no.code(), "not_a_web_page", "{no:?}");
    assert!(world.read("one", "a.test", "/page").await.is_ok());
}

#[tokio::test]
async fn a_refusal_that_is_final_outlives_every_release() {
    for (path, says) in [
        ("/busy", "429"),
        ("/forbidden", "403"),
        ("/check", "bot check"),
        ("/check-as-a-page", "bot check"),
        ("/members", "401"),
        ("/to-login", "sign-in page"),
        ("/form", "sign-in page"),
    ] {
        let mut world = strict_world(20).await;
        world.read("one", "a.test", "/kept").await.unwrap();
        assert!(stopped(world.read("one", "a.test", path).await).contains(says), "{path}");
        for host in [Some("a.test"), None] {
            let released = world.reader.release(host, Some(5)).await;
            assert_eq!(released, Released { again: vec![], closed: vec!["a.test".into()] });
        }
        world.restart().await;
        let no = world.read("two", "a.test", "/more").await.unwrap_err();
        assert!(matches!(no, No::Stopped { for_good: true, .. }), "{no:?}");
        assert!(world.read("two", "a.test", "/kept").await.unwrap().from_store, "what was read stays");
        assert_eq!(world.pages("a.test"), ["/kept", path]);
        assert!(world.of("a.test").stopped.unwrap().refused);
    }
}

#[tokio::test]
async fn a_site_that_only_gave_no_answer_can_be_released_all_the_same() {
    let world = strict_world(20).await;
    for _ in 0..3 {
        world.read("one", "a.test", "/hang").await.unwrap_err();
    }
    assert!(!world.of("a.test").stopped.unwrap().refused);
    assert_eq!(world.reader.release(None, None).await.again, ["a.test"]);
    assert!(world.read("one", "a.test", "/page").await.is_ok());
}

#[tokio::test]
async fn a_sign_in_is_no_refusal_where_that_was_not_asked_for() {
    let world = world().await;
    for (path, status) in [("/members", 401), ("/to-login", 302), ("/form", 200)] {
        assert_eq!(world.read("one", "a.test", path).await.unwrap().page.said.status, status);
    }
    assert_eq!(world.of("a.test").pages, None);
}

#[tokio::test]
async fn two_limits_ask_the_same_site_one_after_the_other() {
    let world = world().await;
    let turns = Turns::default();
    let mut readers = Vec::new();
    for (name, project) in [("tables", "one"), ("makers", "two")] {
        let section = ReadingSection { projects: vec![project.into()], ..world.section.clone() };
        let limit = settings::checked(&BTreeMap::from([(name.to_owned(), section)])).unwrap().remove(0);
        let reader = Reader::open(limit, world.dir.path(), world.store.clone(), how(), &turns).await.unwrap();
        reader.allow(project, &[format!("a.test:{}", world.port)]);
        readers.push((Arc::new(reader), who(project)));
    }
    let reads = (0..6).map(|n| {
        let (reader, asks) = &readers[n % 2];
        let url = world.url("a.test", &format!("/{n}"));
        async move { reader.read(&url, asks, PATIENCE).await.map(|_| ()) }
    });
    for got in futures::future::join_all(reads).await {
        got.unwrap();
    }
    let asked = world.asked();
    assert_eq!(asked.len(), 8, "six pages, and its robots.txt for each limit");
    one_by_one(&asked, SECOND);
}

#[tokio::test]
async fn agents_are_told_the_rules_only_some_limits_have() {
    let strict = strict_world(20).await;
    let usual = world().await;
    for (told, plain) in [
        (strict.reader.told("one"), usual.reader.told("one")),
        (strict.reader.told_short("one"), usual.reader.told_short("one")),
    ] {
        for rule in ["At most 20 pages are ever asked of one site", "Only web pages are read", "is closed for good"] {
            assert!(told.contains(rule) && !plain.contains(rule), "{told}");
        }
        assert!(!told.contains("  -  "), "{told}");
    }
}

#[test]
fn a_time_as_people_read_it() {
    assert_eq!(clock(0), "1970-01-01 00:00:00.000");
    assert_eq!(clock(1_798_416_665_250), "2026-12-28 00:11:05.250");
}
