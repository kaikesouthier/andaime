//! The driver against a scripted browser, and against what a real one sent (`recorded.jsonl`:
//! Chromium 156 in an agent's sandbox without a network). The scripts themselves are tested in a
//! real browser, by `tests/look_browser/`.

use super::focus::FOCUS_JS;
use super::picture::PICTURE_JS;
use super::watch::own;
use super::*;
use crate::cdp::CdpError;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const RECORDED: &str = include_str!("recorded.jsonl");

/// What the scripted browser does with the pages of its server.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Shown(u16),
    /// Sends the visitor to another site.
    Elsewhere,
    Refused,
    /// Nobody listens when it is asked for these times of all, and it is shown before and after.
    Away(u32, u32),
    /// Never answers.
    Silent,
    /// Takes the browser down with it.
    Deadly,
}

struct Browser {
    pages: fn(&str) -> Page,
    log: Arc<Mutex<Vec<Value>>>,
    queue: VecDeque<Value>,
    /// The navigation that waits for its request to be let go: its call and its page.
    waiting: Option<(u64, String)>,
    gone: bool,
    loads: u32,
    asked: u32,
}

impl Browser {
    fn answer(&mut self, id: u64, result: &Value) {
        self.queue.push_back(json!({"id": id, "result": result}));
    }

    fn event(&mut self, method: &str, params: &Value) {
        self.queue.push_back(json!({"method": method, "params": params, "sessionId": "S"}));
    }

    fn paused(&mut self, id: &str, url: &str, status: Option<u16>) {
        let mut params = json!({"requestId": id, "frameId": "F", "resourceType": "Document", "request": {"url": url}});
        if let Some(status) = status {
            params["responseStatusCode"] = json!(status);
        }
        self.event("Fetch.requestPaused", &params);
    }

    fn commit(&mut self) {
        self.loads += 1;
        let loader = format!("L{}", self.loads);
        if let Some((id, _)) = self.waiting.take() {
            self.answer(id, &json!({"frameId": "F", "loaderId": loader}));
        }
        for name in ["init", "load", "networkIdle"] {
            self.event("Page.lifecycleEvent", &json!({"frameId": "F", "loaderId": loader, "name": name}));
        }
    }
}

#[async_trait]
impl Transport for Browser {
    async fn send(&mut self, message: String) -> Result<(), CdpError> {
        let m: Value = serde_json::from_str(&message).unwrap();
        self.log.lock().unwrap().push(m.clone());
        let (id, p) = (m["id"].as_u64().unwrap(), &m["params"]);
        match m["method"].as_str().unwrap() {
            "Browser.getVersion" => self.answer(id, &json!({"product": "Chrome/156"})),
            "Target.createTarget" => self.answer(id, &json!({"targetId": "T"})),
            "Target.attachToTarget" => self.answer(id, &json!({"sessionId": "S"})),
            "Page.getFrameTree" => self.answer(id, &json!({"frameTree": {"frame": {"id": "F"}}})),
            "Page.createIsolatedWorld" => self.answer(id, &json!({"executionContextId": 7})),
            "Page.navigate" => {
                let url = p["url"].as_str().unwrap().to_owned();
                self.asked += 1;
                self.waiting = Some((id, url.clone()));
                self.paused("ask", &url, None);
            }
            "Fetch.continueRequest" => {
                self.answer(id, &json!({}));
                let url = self.waiting.as_ref().map(|w| w.1.clone()).unwrap_or_default();
                match (self.pages)(Url::parse(&url).unwrap().path()) {
                    _ if p["requestId"] == "answer" => self.commit(),
                    Page::Shown(status) => self.paused("answer", &url, Some(status)),
                    Page::Elsewhere => self.paused("ask", "https://elsewhere.example/", None),
                    Page::Refused => {
                        let (id, _) = self.waiting.take().unwrap();
                        self.answer(id, &json!({"frameId": "F", "errorText": "net::ERR_EMPTY_RESPONSE"}));
                    }
                    Page::Away(from, to) if (from..=to).contains(&self.asked) => {
                        let (id, _) = self.waiting.take().unwrap();
                        self.answer(id, &json!({"frameId": "F", "errorText": "net::ERR_CONNECTION_REFUSED"}));
                    }
                    Page::Away(..) => self.paused("answer", &url, Some(200)),
                    Page::Silent => {}
                    Page::Deadly => self.gone = true,
                }
            }
            "Fetch.failRequest" => {
                self.answer(id, &json!({}));
                let (id, _) = self.waiting.take().unwrap();
                self.answer(id, &json!({"frameId": "F", "errorText": "net::ERR_BLOCKED_BY_CLIENT"}));
            }
            "Page.getLayoutMetrics" => self.answer(
                id,
                &json!({"cssLayoutViewport": {"clientWidth": 375}, "cssContentSize": {"height": 9000},
                        "cssVisualViewport": {"clientHeight": 812, "pageY": 100}}),
            ),
            "Page.captureScreenshot" => self.answer(id, &json!({"data": "iVBOR"})),
            "Network.loadNetworkResource" => {
                let status = if p["url"].as_str().unwrap().ends_with("/gone") { 404 } else { 200 };
                self.answer(id, &json!({"resource": {"httpStatusCode": status, "stream": "9"}}));
            }
            "Runtime.callFunctionOn" => {
                let script = p["functionDeclaration"].as_str().unwrap();
                let value = if script.contains(PICTURE_JS) {
                    json!({"data": "/9j/AA", "columns": 2})
                } else if script.contains(PROBLEMS_JS) {
                    json!({"title": "Plans", "found": [{"kind": "small_text", "text": "tiny", "count": 3},
                                                       {"kind": "sideways_scroll", "text": "wide"}],
                           "links": [{"to": "/gone", "from": "`a`"}, {"to": "/fine", "from": "`b`"},
                                     {"to": "/logout", "from": "`c`"}]})
                } else if script.contains(FOCUS_JS) {
                    json!({"name": "`a`", "seen": true, "clip": {"x": 0, "y": 0, "width": 9, "height": 9, "scale": 1}})
                } else {
                    json!({"moved": 0.4, "pushed": "`h1` moved"})
                };
                self.answer(id, &json!({"result": {"type": "object", "value": value}}));
            }
            "Runtime.evaluate" => {
                let here = "http://127.0.0.1:4173/plans";
                self.answer(id, &json!({"result": {"type": "string", "value": here}}));
            }
            _ => self.answer(id, &json!({})),
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<String, CdpError> {
        if let Some(message) = self.queue.pop_front() {
            return Ok(message.to_string());
        }
        if self.gone {
            return Err(CdpError::Closed);
        }
        // A real browser stays quiet; time runs on.
        std::future::pending().await
    }
}

fn view(path: &str, width: u32) -> View {
    View { path: path.into(), width, theme: Theme::Light }
}

fn visit(views: Vec<View>) -> Visit {
    Visit {
        origin: Url::parse("http://127.0.0.1:4173/").unwrap(),
        views,
        cookies: Vec::new(),
        sign_in: None,
        wait_for: None,
        actions: Vec::new(),
        full_page: true,
        load_timeout: Duration::from_secs(20),
        deadline: Instant::now() + Duration::from_secs(60),
    }
}

/// What `visit` gives in a browser whose server has `pages`, and what the browser was asked.
async fn seen(pages: fn(&str) -> Page, visit: &Visit) -> (Result<Report, BrowseError>, Vec<Value>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (queue, waiting) = (VecDeque::new(), None);
    let browser = Browser { pages, log: Arc::clone(&log), queue, waiting, gone: false, loads: 0, asked: 0 };
    let report = look(Cdp::new(browser), visit).await;
    let asked = log.lock().unwrap().clone();
    (report, asked)
}

fn asked<'a>(log: &'a [Value], method: &str) -> Vec<&'a Value> {
    log.iter().filter(|m| m["method"] == method).map(|m| &m["params"]).collect()
}

#[tokio::test(start_paused = true)]
async fn a_view_is_photographed_measured_and_its_links_are_followed_once() {
    let (report, log) = seen(|_| Page::Shown(200), &visit(vec![view("/plans", 375), view("/plans", 1440)])).await;
    let report = report.unwrap();
    assert_eq!((report.browser.as_str(), report.seen.len(), report.left_out), ("Chrome/156", 2, 0));
    let [phone, desk] = &report.seen[..] else { panic!("two views") };
    assert!(phone.shown() && phone.title == "Plans" && phone.at.is_none() && phone.height == 9000);
    assert_eq!(phone.shot, Some(Shot { jpeg: "/9j/AA".into(), columns: 2, cut: true }));
    let kinds = |seen: &Seen| seen.problems.iter().map(|p| p.kind).collect::<Vec<_>>();
    assert_eq!(kinds(phone), [Kind::SidewaysScroll, Kind::BrokenLink, Kind::LayoutShift, Kind::SmallText]);
    assert_eq!(kinds(desk), [Kind::SidewaysScroll, Kind::NoFocusStyle, Kind::LayoutShift, Kind::SmallText]);
    assert!(phone.problems[1].text.contains("`a` leads to /gone, which answers 404"));

    let followed: Vec<&str> =
        asked(&log, "Network.loadNetworkResource").iter().map(|p| p["url"].as_str().unwrap()).collect();
    assert_eq!(followed, ["http://127.0.0.1:4173/gone", "http://127.0.0.1:4173/fine"], "each once, and no logout");
    let screens = asked(&log, "Emulation.setDeviceMetricsOverride");
    assert_eq!(screens[0], &json!({"width": 375, "height": 812, "deviceScaleFactor": 2, "mobile": true}));
    assert_eq!(screens[1], &json!({"width": 1440, "height": 900, "deviceScaleFactor": 1, "mobile": false}));
    assert_eq!(asked(&log, "Page.captureScreenshot")[0]["clip"]["height"], 6000.0);
    assert_eq!(log.last().unwrap()["method"], "Browser.close");
}

#[tokio::test(start_paused = true)]
async fn only_the_screen_is_shown_when_the_whole_page_is_not_wanted() {
    let (report, log) = seen(|_| Page::Shown(200), &Visit { full_page: false, ..visit(vec![view("/", 375)]) }).await;
    let clip = &asked(&log, "Page.captureScreenshot")[0]["clip"];
    assert_eq!((&clip["y"], &clip["height"]), (&json!(100.0), &json!(812.0)));
    assert!(!report.unwrap().seen[0].shot.as_ref().unwrap().cut);
}

#[tokio::test(start_paused = true)]
async fn a_page_that_cannot_be_shown_is_told_and_the_others_are_shown() {
    let pages = |path: &str| match path {
        "/away" => Page::Elsewhere,
        "/down" => Page::Refused,
        "/lost" => Page::Shown(404),
        _ => Page::Shown(200),
    };
    let views = ["/away", "/down", "/lost", "/"].map(|path| view(path, 375));
    let report = seen(pages, &visit(views.to_vec())).await.0.unwrap();
    let why = |n: usize| report.seen[n].failed.clone().unwrap_or_default();
    assert!(why(0).contains("https://elsewhere.example/") && why(0).contains("somewhere else"), "{}", why(0));
    assert!(why(1).contains("ERR_EMPTY_RESPONSE"), "{}", why(1));
    assert_eq!((report.seen[2].status, report.seen[2].shown()), (Some(404), false));
    assert!(report.seen[3].shown());
}

/// Seen live: a build tries what it built on the port that `look` waits for. Its server answered, went away,
/// and every page was told to be broken until the real one came, eight seconds later.
#[tokio::test(start_paused = true)]
async fn a_server_that_goes_away_for_a_moment_is_waited_for() {
    let views = vec![view("/", 375), view("/", 1440), view("/plans", 375)];
    let (report, log) = seen(|_| Page::Away(1, 8), &visit(views.clone())).await;
    let report = report.unwrap();
    assert!(report.seen.iter().all(Seen::shown), "{:?}", report.seen);
    assert_eq!((report.seen.len(), asked(&log, "Page.navigate").len()), (3, 8 + 3));
    assert!(!report.seen[0].problems.iter().any(|p| p.kind == Kind::FailedRequest), "{:?}", report.seen[0].problems);

    // The first view was another server's: it is taken again.
    let (report, log) = seen(|_| Page::Away(2, 4), &visit(views.clone())).await;
    let report = report.unwrap();
    assert!(report.seen.iter().all(Seen::shown) && report.seen.len() == 3 && report.left_out == 0);
    assert_eq!(asked(&log, "Page.navigate").len(), 1 + 3 + 1 + 3);

    // One that never comes back is waited for once, not for each page.
    let began = Instant::now();
    let (report, _) = seen(|_| Page::Away(2, 9_999), &visit(views)).await;
    let report = report.unwrap();
    assert_eq!(report.seen.iter().map(Seen::shown).collect::<Vec<_>>(), [true, false, false]);
    assert!(began.elapsed() < COMES_BACK + Duration::from_secs(5), "{:?}", began.elapsed());
}

#[tokio::test(start_paused = true)]
async fn when_time_or_the_browser_runs_out_what_was_seen_is_kept() {
    let slow = |path: &str| if path == "/slow" { Page::Silent } else { Page::Shown(200) };
    let views = vec![view("/", 375), view("/slow", 375), view("/", 1440)];
    let hurried = Visit { deadline: Instant::now() + Duration::from_secs(10), ..visit(views.clone()) };
    let report = seen(slow, &hurried).await.0.unwrap();
    assert_eq!((report.seen.len(), report.left_out), (1, 2));

    let deadly = |path: &str| if path == "/slow" { Page::Deadly } else { Page::Shown(200) };
    let report = seen(deadly, &visit(views)).await.0.unwrap();
    assert_eq!((report.seen.len(), report.left_out), (2, 1));
    assert!(report.seen[0].shown() && report.seen[1].failed.is_some());
    assert!(seen(deadly, &visit(vec![view("/slow", 375)])).await.0.is_err(), "nothing was seen at all");
}

#[test]
fn what_a_real_page_could_not_load_is_sorted() {
    let mut watch = Watch { port: Some(44827), frame: "F".into(), ..Watch::default() };
    for line in RECORDED.lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        watch.event(event["method"].as_str().unwrap(), &event["params"]);
    }
    assert_eq!(watch.failed, ["GET /missing.css answered 404", "GET /broken.png answered 404"]);
    assert!(watch.no_icon, "a missing icon is a finding of its own, not a failed request");
    assert_eq!(watch.hosts.len(), 1, "{:?}", watch.hosts);
    assert!(watch.hosts.values().all(|failed| *failed), "the sandbox has no network");
}

#[test]
fn only_the_agents_own_server_is_opened() {
    let own = |url: &str| own(&Url::parse(url).unwrap(), Some(4173));
    for url in ["http://127.0.0.1:4173/a", "http://localhost:4173/", "http://[::1]:4173/", "ws://127.0.0.1:4173/hmr"] {
        assert!(own(url), "{url}");
    }
    for url in [
        "http://127.0.0.1:7300/",
        "https://127.0.0.1:4173/",
        "http://localhost.example.org:4173/",
        "http://10.0.0.1:4173/",
        "http://169.254.169.254/",
        "file:///etc/passwd",
        "data:text/html,x",
    ] {
        assert!(!own(url), "{url}");
    }
}

#[test]
fn what_is_found_twice_is_told_once() {
    let found = |kind, text: &str| Problem::new(kind, text, 2);
    let mut problems = vec![found(Kind::SmallText, "a"), found(Kind::ConsoleError, "b"), found(Kind::SmallText, "a")];
    merge(&mut problems);
    assert_eq!(problems, [found(Kind::ConsoleError, "b"), Problem::new(Kind::SmallText, "a", 4)]);
}

#[test]
fn a_view_is_named_as_people_would() {
    let night = View { path: "/plans".into(), width: 767, theme: Theme::Dark };
    assert_eq!((night.to_string().as_str(), night.touch()), ("/plans at 767 px, dark", true));
    assert!(!view("/", 768).touch());
    assert!(Kind::Blank < Kind::SidewaysScroll && Kind::SidewaysScroll < Kind::MissingIcon, "worst first");
}
