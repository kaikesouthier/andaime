//! Whose request goes out to the service, and with what.

use super::*;
use crate::hub::testing::enroll_as;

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
