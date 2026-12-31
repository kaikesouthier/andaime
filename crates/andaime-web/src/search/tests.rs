//! Search tests against recorded answers: no network.

use super::merge::{on_topic, terms};
use super::*;
use std::sync::Mutex as StdMutex;

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../tests/fixtures/search/", $name)).to_vec()
    };
}

/// Answers by host from a table, and remembers what was asked.
#[derive(Default)]
struct Recorded {
    answers: HashMap<&'static str, Response>,
    asked: StdMutex<Vec<Request>>,
}

impl Recorded {
    fn with(mut self, host: &'static str, status: u16, body: Vec<u8>) -> Self {
        self.answers.insert(host, Response { status, headers: Vec::new(), body });
        self
    }

    fn with_headers(mut self, host: &'static str, status: u16, headers: &[(&str, &str)], body: Vec<u8>) -> Self {
        let headers = headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        self.answers.insert(host, Response { status, headers, body });
        self
    }

    fn hosts_asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().iter().map(|r| r.url.host_str().unwrap().to_owned()).collect()
    }
}

#[async_trait]
impl Http for Recorded {
    async fn get(&self, request: &Request) -> Result<Response, String> {
        self.asked.lock().unwrap().push(request.clone());
        let host = request.url.host_str().unwrap_or_default();
        self.answers.get(host).cloned().ok_or_else(|| format!("{host} could not be reached"))
    }
}

fn all_free() -> Recorded {
    Recorded::default()
        .with("html.duckduckgo.com", 200, fixture!("duckduckgo.html"))
        .with("api.marginalia.nu", 200, fixture!("marginalia.json"))
        .with("en.wikipedia.org", 200, fixture!("wikipedia.json"))
        .with("api.github.com", 200, fixture!("github.json"))
        .with("api.stackexchange.com", 200, fixture!("stackexchange.json"))
        .with("hn.algolia.com", 200, fixture!("hackernews.json"))
}

fn query(max: usize) -> Query {
    Query::new("proxmox backup hosting", Some(max), None, None).unwrap()
}

fn search(http: Arc<Recorded>, searxng: bool, brave: bool) -> Search {
    let searxng = searxng.then(|| SearxNg::new(Url::parse("http://searx.internal:8888/").unwrap()));
    Search::standard(http, searxng, brave.then(|| "test-key".to_owned()))
}

#[test]
fn each_backend_reads_its_recorded_answer() {
    let q = query(10);
    let ok = |body: Vec<u8>| Response { status: 200, headers: Vec::new(), body };
    let ddg = DuckDuckGo.parse(&q, &ok(fixture!("duckduckgo.html"))).unwrap();
    assert_eq!(ddg.len(), 3, "the ad and DuckDuckGo's own link are dropped: {ddg:?}");
    assert_eq!(ddg[0].url, "https://pbs.proxmox.com/docs/installation.html");
    assert_eq!(ddg[0].title, "Installation — Proxmox Backup Server");
    assert_eq!(ddg[0].snippet, "You can install Proxmox Backup Server on top of Debian & use it for VM backups.");
    let wiki = Wikipedia.parse(&q, &ok(fixture!("wikipedia.json"))).unwrap();
    assert_eq!(wiki[0].url, "https://en.wikipedia.org/wiki/Proxmox_Virtual_Environment");
    assert_eq!(
        wiki[0].snippet,
        "Proxmox Virtual Environment (Proxmox VE) is a virtualization platform \"for servers\""
    );
    let gh = GitHub.parse(&q, &ok(fixture!("github.json"))).unwrap();
    assert_eq!(gh.len(), 1, "an item without a URL is dropped");
    assert_eq!(gh[0].snippet, "A client for Proxmox Backup Server (321 stars, Rust)");
    let se = StackExchange.parse(&q, &ok(fixture!("stackexchange.json"))).unwrap();
    assert_eq!(se[0].title, "How to back up Proxmox VMs & containers?");
    assert_eq!(se[0].snippet, "score 14, 3 answers, answered; tags: proxmox, backup");
    let hn = HackerNews.parse(&q, &ok(fixture!("hackernews.json"))).unwrap();
    assert_eq!(hn[1].url, "https://news.ycombinator.com/item?id=39000002", "a text post links to its thread");
    let m = Marginalia.parse(&q, &ok(fixture!("marginalia.json"))).unwrap();
    assert_eq!(m.len(), 2);
    let sx = SearxNg::new(Url::parse("http://s/").unwrap()).parse(&q, &ok(fixture!("searxng.json"))).unwrap();
    assert_eq!(sx[0].title, "Proxmox Backup Server - Overview");
    let brave = Brave::new("k".into()).parse(&q, &ok(fixture!("brave.json"))).unwrap();
    assert_eq!(brave[0].title, "Proxmox Backup Server & hosting");
    assert_eq!(brave[0].snippet, "A guide to Proxmox backups. … Set up a datastore. … Schedule sync jobs.");
}

#[test]
fn requests_carry_the_query_and_the_key_only_in_a_header() {
    let q = Query::new("rust  async\tio", Some(5), Some("https://Docs.Rs/"), Some("pt_br")).unwrap();
    assert_eq!(
        (q.text.as_str(), q.site.as_deref(), q.lang.as_deref()),
        ("rust async io", Some("docs.rs"), Some("pt-BR"))
    );
    let ddg = DuckDuckGo.request(&q).unwrap();
    assert_eq!(ddg.url.as_str(), "https://html.duckduckgo.com/html/?q=rust+async+io+site%3Adocs.rs&kl=wt-pt");
    let m = Marginalia.request(&q).unwrap();
    assert_eq!(m.url.as_str(), "https://api.marginalia.nu/public/search/rust%20async%20io%20site:docs.rs?count=10");
    let brave = Brave::new("secret-key".into()).request(&q).unwrap();
    assert!(!brave.url.as_str().contains("secret-key"));
    assert!(brave.headers.contains(&("X-Subscription-Token".to_owned(), "secret-key".to_owned())));
    assert!(!format!("{:?}", Brave::new("secret-key".into())).contains("secret-key"));
    // Site-specific APIs sit out a search of another site.
    for b in [&Wikipedia as &dyn Backend, &GitHub, &StackExchange, &HackerNews] {
        assert!(b.request(&q).is_none(), "{}", b.name());
    }
    let gh = Query::new("x", None, Some("github.com"), None).unwrap();
    assert!(GitHub.request(&gh).is_some());
    assert!(Query::new("  ", None, None, None).is_err());
    assert!(Query::new("x", None, Some("not a host"), None).is_err());
    assert!(Query::new("x", None, None, Some("english")).is_err());
    assert_eq!(Query::new("x", Some(99), None, None).unwrap().max_results, MAX_RESULTS);
}

#[test]
fn urls_that_are_one_page_merge() {
    assert_eq!(canonical("https://www.Example.org/a/?utm_source=x#frag"), "example.org/a");
    assert_eq!(canonical("http://example.org/a"), "example.org/a");
    assert_eq!(canonical("https://example.org/a?id=3&fbclid=z"), "example.org/a?id=3");
    assert_ne!(canonical("https://example.org/a?id=3"), canonical("https://example.org/a?id=4"));
}

#[tokio::test(start_paused = true)]
async fn the_free_tier_is_merged_and_later_tiers_are_not_asked_when_it_is_enough() {
    let http = Arc::new(all_free());
    let s = search(Arc::clone(&http), true, true);
    let report = s.search(&query(5)).await;
    assert_eq!(report.results.len(), 5);
    let hosts = http.hosts_asked();
    assert!(!hosts.iter().any(|h| h == "searx.internal" || h == "api.search.brave.com"), "{hosts:?}");
    // The installation page was found by two engines: it is first, once.
    let first = &report.results[0];
    assert_eq!(first.hit.url, "https://pbs.proxmox.com/docs/installation.html");
    assert_eq!(first.from, ["duckduckgo", "marginalia"]);
    let urls: Vec<String> = report.results.iter().map(|m| canonical(&m.hit.url)).collect();
    let mut unique = urls.clone();
    unique.dedup();
    assert_eq!(urls.len(), unique.len());
    let text = render(&query(5), &report);
    assert!(text.starts_with("Search: \"proxmox backup hosting\"\nAnswered: duckduckgo (3), marginalia (2), wikipedia (2), github (1), stackexchange (1), hackernews (2)\n"), "{text}");
    assert!(
        text.contains("\n1. Installation — Proxmox Backup Server\n   https://pbs.proxmox.com/docs/installation.html\n")
    );
}

#[tokio::test(start_paused = true)]
async fn a_refusing_backend_is_skipped_and_the_next_tier_fills_in() {
    let http = Arc::new(
        Recorded::default()
            .with("html.duckduckgo.com", 202, fixture!("duckduckgo-challenge.html"))
            .with("api.marginalia.nu", 503, b"busy".to_vec())
            .with_headers(
                "api.github.com",
                403,
                &[("x-ratelimit-remaining", "0"), ("retry-after", "30")],
                fixture!("github-rate-limited.json"),
            )
            .with("searx.internal", 200, fixture!("searxng.json"))
            .with("api.search.brave.com", 200, fixture!("brave.json")),
    );
    let s = search(Arc::clone(&http), true, true);
    let report = s.search(&query(10)).await;
    let skipped = |name: &str| {
        report.backends.iter().find(|(n, _)| *n == name).map(|(_, a)| match a {
            Answer::Skipped(why) => why.clone(),
            Answer::Hits(n) => format!("{n} hits"),
        })
    };
    assert_eq!(skipped("duckduckgo").unwrap(), "refused: a bot check (HTTP 202)");
    assert_eq!(skipped("marginalia").unwrap(), "rate limited");
    assert_eq!(skipped("github").unwrap(), "rate limited for 30 s");
    assert!(skipped("wikipedia").unwrap().contains("could not be reached"));
    // No general engine answered, so SearXNG was asked, and then Brave, since the list is short.
    let names: Vec<&str> = report.results.iter().flat_map(|m| m.from.clone()).collect();
    assert!(names.contains(&"searxng") && names.contains(&"brave"), "{names:?}");
    let order: Vec<&str> = report.backends.iter().map(|(n, _)| *n).collect();
    assert_eq!(order.last(), Some(&"brave"));

    // The refusing backends rest: a second search does not ask them.
    let before = http.hosts_asked().len();
    let again = s.search(&query(10)).await;
    let asked_after: Vec<String> = http.hosts_asked().split_off(before);
    assert!(!asked_after.iter().any(|h| h == "html.duckduckgo.com" || h == "api.github.com"), "{asked_after:?}");
    assert!(
        again
            .backends
            .iter()
            .any(|(n, a)| *n == "duckduckgo" && matches!(a, Answer::Skipped(w) if w.starts_with("resting")))
    );
    // GitHub's rest ends after the time it named.
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(s.resting("github").is_none());
    assert!(s.resting("duckduckgo").is_some());
}

#[tokio::test(start_paused = true)]
async fn the_owners_service_is_asked_first_and_the_others_fill_in_when_it_fails() {
    let own = || SearxNg::new(Url::parse("https://search.example/").unwrap()).with_key("own-key", SearxNgAuth::Bearer);
    let request = own().first().request(&query(5)).unwrap();
    assert!(request.url.as_str().ends_with("&format=json&count=10"), "{}", request.url);
    assert!(request.headers.contains(&("Authorization".to_owned(), "Bearer own-key".to_owned())));

    let http = Arc::new(all_free().with("search.example", 200, fixture!("searxng.json")));
    let s = search(Arc::clone(&http), true, false).led_by(Some(own()));
    assert_eq!(s.backends().first(), Some(&vec!["first"]));
    let enough = s.search(&query(1)).await;
    assert_eq!((http.hosts_asked(), enough.results.len()), (vec!["search.example".to_owned()], 1));

    let http = Arc::new(all_free().with_headers("search.example", 429, &[("retry-after", "20")], Vec::new()));
    let s = search(Arc::clone(&http), true, false).led_by(Some(own()));
    let report = s.search(&query(5)).await;
    assert_eq!(report.results.len(), 5, "the free ones answered");
    assert!(s.resting("first").unwrap().contains("resting 20 s"), "it is asked again when it said so");
}

#[tokio::test(start_paused = true)]
async fn off_topic_api_results_are_dropped_and_nothing_found_is_said() {
    let http = Arc::new(all_free());
    let s = search(Arc::clone(&http), false, false);
    let q = Query::new("kubernetes ingress annotations", Some(20), None, None).unwrap();
    let report = s.search(&q).await;
    // DuckDuckGo is a general engine: its results stay. The APIs' answers are about Proxmox.
    assert!(report.results.iter().all(|m| m.from.iter().all(|f| matches!(*f, "duckduckgo" | "marginalia"))));
    let empty = Search::new(Arc::new(Recorded::default()), vec![vec![Arc::new(DuckDuckGo)]]);
    let report = empty.search(&query(5)).await;
    let text = render(&query(5), &report);
    assert!(text.contains("Answered: none") && text.contains("No results."), "{text}");
}

#[tokio::test(start_paused = true)]
async fn a_backend_is_paced_across_searches() {
    let http = Arc::new(all_free());
    let s = Search::new(Arc::clone(&http) as Arc<dyn Http>, vec![vec![Arc::new(GitHub)]]);
    let start = Instant::now();
    s.search(&query(1)).await;
    s.search(&query(1)).await;
    assert_eq!(start.elapsed(), Duration::from_secs(6), "GitHub's second search waits its turn");
}

#[test]
fn searxng_accepts_a_server_or_a_gateway_address_and_keeps_the_key_in_a_header() {
    let q = Query::new("rust async", Some(5), Some("docs.rs"), Some("pt-BR")).unwrap();
    // A direct SearXNG server: `search` is appended to its base.
    let direct = SearxNg::new(Url::parse("http://searx.internal:8888/").unwrap());
    let req = direct.request(&q).unwrap();
    assert_eq!(
        req.url.as_str(),
        "http://searx.internal:8888/search?q=rust+async+site%3Adocs.rs&format=json&language=pt-BR"
    );
    assert_eq!(req.headers, vec![("Accept".to_owned(), "application/json".to_owned())]);
    // A gateway whose URL already names the search endpoint: used as given.
    let gateway = Url::parse("http://gw.internal:8080/v1/search").unwrap();
    let keyed = SearxNg::new(gateway.clone()).with_key(" secret-key ", SearxNgAuth::ApiKey);
    let req = keyed.request(&q).unwrap();
    assert_eq!(
        req.url.as_str(),
        "http://gw.internal:8080/v1/search?q=rust+async+site%3Adocs.rs&format=json&language=pt-BR"
    );
    assert!(!req.url.as_str().contains("secret-key"));
    assert!(req.headers.contains(&("X-API-Key".to_owned(), "secret-key".to_owned())));
    assert!(!format!("{keyed:?}").contains("secret-key"));
    // A trailing slash on the gateway address is the same endpoint.
    let slash = SearxNg::new(Url::parse("http://gw.internal:8080/v1/search/").unwrap());
    assert_eq!(slash.request(&q).unwrap().url.path(), "/v1/search");
    // Bearer auth, and a blank key counts as none.
    let bearer = SearxNg::new(gateway.clone()).with_key("secret-key", SearxNgAuth::Bearer);
    let req = bearer.request(&q).unwrap();
    assert!(req.headers.contains(&("Authorization".to_owned(), "Bearer secret-key".to_owned())));
    assert!(!req.headers.iter().any(|(k, _)| k == "X-API-Key"));
    let blank = SearxNg::new(gateway).with_key("  ", SearxNgAuth::Bearer);
    assert_eq!(blank.request(&q).unwrap().headers.len(), 1, "no empty Authorization header");
}

#[test]
fn searxng_answers_and_errors() {
    let q = query(5);
    let gateway = SearxNg::new(Url::parse("http://gw.internal:8080/v1/search").unwrap());
    let keyed = gateway.clone().with_key("k", SearxNgAuth::ApiKey);
    let ok = |status: u16, body: &[u8]| Response { status, headers: Vec::new(), body: body.to_vec() };
    let hits = gateway.parse(&q, &ok(200, &fixture!("searxng.json"))).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].snippet, "Enterprise backup solution for VMs, containers and hosts.");
    // A gateway that calls the snippet `snippet` is read too.
    let snippet =
        gateway.parse(&q, &ok(200, br#"{"results":[{"title":"T","url":"https://t.org/","snippet":"S"}]}"#)).unwrap();
    assert_eq!(snippet[0].snippet, "S");
    // Empty results are an answer; a JSON object with no results list is not.
    assert!(gateway.parse(&q, &ok(200, br#"{"results":[]}"#)).unwrap().is_empty());
    let err = gateway.parse(&q, &ok(200, br#"{"error":"nope"}"#)).unwrap_err();
    assert!(matches!(&err, Failure::Failed(w) if w.contains("no results list")), "{err:?}");
    assert!(gateway.parse(&q, &ok(200, b"<html>")).is_err());
    // A refused key is named, and no key value or URL appears in the message.
    let err = keyed.parse(&q, &ok(401, b"")).unwrap_err();
    assert!(matches!(&err, Failure::Failed(w) if w.contains("API key") && w.contains("401")), "{err:?}");
    let err = keyed.parse(&q, &ok(403, b"")).unwrap_err();
    assert!(matches!(&err, Failure::Failed(w) if w.contains("API key") && w.contains("403")), "{err:?}");
    let err = gateway.parse(&q, &ok(403, b"")).unwrap_err();
    assert!(matches!(&err, Failure::Failed(w) if w.contains("search.formats")), "{err:?}");
    let err = gateway.parse(&q, &ok(429, b"")).unwrap_err();
    assert!(matches!(&err, Failure::RateLimited(None)), "{err:?}");
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_searxng_rests_for_the_time_it_names() {
    let http = Arc::new(Recorded::default().with_headers(
        "gw.internal",
        429,
        &[("retry-after", "7")],
        br#"{"error":"too many requests"}"#.to_vec(),
    ));
    let backend = SearxNg::new(Url::parse("http://gw.internal:8080/v1/search").unwrap());
    let s = Search::new(Arc::clone(&http) as Arc<dyn Http>, vec![vec![Arc::new(backend)]]);
    let report = s.search(&query(5)).await;
    assert_eq!(report.backends, vec![("searxng", Answer::Skipped("rate limited for 7 s".to_owned()))]);
    let before = http.hosts_asked().len();
    let again = s.search(&query(5)).await;
    assert_eq!(again.backends[0].0, "searxng");
    assert!(matches!(&again.backends[0].1, Answer::Skipped(w) if w.starts_with("resting")));
    assert_eq!(http.hosts_asked().len(), before, "a resting backend is not asked");
    tokio::time::advance(Duration::from_secs(8)).await;
    assert!(s.resting("searxng").is_none(), "the rest ends when Retry-After says");
}

#[tokio::test(start_paused = true)]
async fn searxng_is_paced_at_one_request_a_second() {
    let http = Arc::new(Recorded::default().with("searx.internal", 200, fixture!("searxng.json")));
    let backend = SearxNg::new(Url::parse("http://searx.internal:8888/").unwrap());
    let s = Search::new(Arc::clone(&http) as Arc<dyn Http>, vec![vec![Arc::new(backend)]]);
    let start = Instant::now();
    s.search(&query(1)).await;
    s.search(&query(1)).await;
    assert_eq!(start.elapsed(), Duration::from_secs(1), "60 requests a minute at most");
}

#[tokio::test]
async fn a_redirect_to_another_origin_is_neither_followed_nor_given_the_keys() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let target = format!("http://{addr_b}/elsewhere");
    let seen_a = tokio::spawn(async move {
        let (mut stream, _) = listener_a.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
        }
        let response =
            format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        String::from_utf8_lossy(&request).into_owned()
    });
    let seen_b = Arc::new(StdMutex::new(Vec::<String>::new()));
    let b = {
        let seen_b = Arc::clone(&seen_b);
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener_b.accept().await {
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                seen_b.lock().unwrap().push(String::from_utf8_lossy(&request).into_owned());
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await;
            }
        })
    };
    let http = ReqwestHttp::new().unwrap();
    let request = Request {
        url: Url::parse(&format!("http://{addr_a}/v1/search")).unwrap(),
        headers: vec![
            ("X-API-Key".to_owned(), "gateway-secret".to_owned()),
            ("X-Subscription-Token".to_owned(), "brave-secret".to_owned()),
        ],
    };
    let response = http.get(&request).await.unwrap();
    assert_eq!(response.status, 302, "the redirect is answered as it is");
    let asked_a = seen_a.await.unwrap();
    let lower = asked_a.to_ascii_lowercase();
    assert!(lower.contains("x-api-key: gateway-secret"), "{asked_a}");
    assert!(lower.contains("x-subscription-token: brave-secret"), "{asked_a}");
    // Give a wrongly followed redirect time to arrive, then check the target saw no request at all.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let asked_b = seen_b.lock().unwrap().clone();
    assert!(asked_b.is_empty(), "the redirect target got the request: {asked_b:?}");
    b.abort();
}

#[tokio::test]
async fn a_searxng_gateway_is_asked_with_its_key_over_http() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
        }
        let body =
            r#"{"results":[{"title":"Gateway result","url":"https://example.org/a","content":"from the gateway"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        String::from_utf8_lossy(&request).into_owned()
    });
    let base = Url::parse(&format!("http://{addr}/v1/search")).unwrap();
    let backend = SearxNg::new(base).with_key("gw-secret", SearxNgAuth::ApiKey);
    let http = Arc::new(ReqwestHttp::new().unwrap());
    let s = Search::new(http, vec![vec![Arc::new(backend)]]);
    let q = Query::new("gateway test", Some(3), None, None).unwrap();
    let report = s.search(&q).await;
    let request = server.await.unwrap();
    let lower = request.to_ascii_lowercase();
    assert!(lower.starts_with("get /v1/search?q=gateway+test&format=json http/1.1"), "{request}");
    assert!(lower.contains("x-api-key: gw-secret"), "{request}");
    assert!(!request.starts_with("GET /v1/search/search"), "the gateway path is used as given");
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].hit.url, "https://example.org/a");
    assert_eq!(report.results[0].hit.snippet, "from the gateway");
}

#[test]
fn on_topic_needs_a_share_of_the_significant_words() {
    let hit =
        |title: &str, url: &str, snippet: &str| Hit { title: title.into(), url: url.into(), snippet: snippet.into() };
    let junk = [hit("Lessons Learned", "https://jesusanswers.org/living", "Living a life of service")];
    assert!(!on_topic("reqwest ClientBuilder dns_resolver custom Resolve example", &junk));
    let good = [hit(
        "ClientBuilder in reqwest - Rust",
        "https://docs.rs/reqwest/latest/reqwest/struct.ClientBuilder.html",
        "A ClientBuilder can be used to create a Client with custom configuration",
    )];
    assert!(on_topic("reqwest ClientBuilder dns_resolver custom Resolve example", &good));
    let trailers = [
        hit("Bluewater Trailers", "https://bluewatertrailers.ca/", "Trailers in Strathroy"),
        hit("Cargo", "https://cargo.example/", "Cargo trailers"),
    ];
    assert!(!on_topic("cargo nextest leaky test tokio junit profile", &trailers), "one word of six is not enough");
    assert!(on_topic("zzqq", &[]), "nothing to judge");
    assert!(on_topic("错误码", &junk), "no word count in this script");
    // Operators are not significant words.
    assert_eq!(terms("site:docs.rs -deprecated tokio::sync"), vec!["tokio", "sync"]);
}
