//! How agents read pages: their tool, their commands, and what they are told of the limits.

use super::*;
use crate::hub::testing::hub_with_worker;
use crate::services::{Services, Times};
use andaime_core::ToolOutput;
use andaime_proto::{Capabilities, ControllerMsg, SERVICE_PATH, ServiceVar};
use andaime_store::NewExec;
use andaime_tools::{Fetched, OutputLimits, read_page};
use axum::body::to_bytes;
use serde_json::json;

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
    // `STORED` is `GET` with the header of who wants no request to go out.
    let (method, cached) = if method == "STORED" { ("GET", "only-if-cached") } else { (method, "max-age=60") };
    let request = Request::builder().method(method).uri(format!("{SERVICE_PATH}/{token}/{rest}"));
    let request = request.header(header::CACHE_CONTROL, cached);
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
    assert_eq!(refused(ask("STORED", format!("pages/{site}/new")).await), (504, "not_in_the_store".into()));
    let (status, headers, _) = ask("STORED", format!("pages/{site}/moved")).await;
    assert_eq!((status, &headers["x-andaime-page"]), (StatusCode::FOUND, &"from the store".parse().unwrap()));
    assert!(headers[header::AGE].to_str().unwrap().parse::<u32>().unwrap() < 60);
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
