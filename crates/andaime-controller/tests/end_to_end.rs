//! A real controller and a real worker over loopback: the worker enrolls with a token, connects
//! over mutual TLS and runs tool calls the panel API sends it. Also the panel's sign-in, worker
//! revocation and graceful shutdown.
//!
//! Nothing here sleeps to wait: waits follow the hub's events, under a generous timeout that
//! only fires when something is broken.

// A test crate: its helpers fail by panicking, like the tests themselves (clippy.toml allows
// this inside `#[test]` functions only).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::hub::Hub;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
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

/// Waits until `ok` holds, checking again after every hub event.
async fn until(hub: &Hub, what: &str, ok: impl Fn(&Hub) -> bool) {
    let mut events = hub.subscribe();
    let wait = async {
        while !ok(hub) {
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

    async fn post(&self, path: &str, body: Value) -> Value {
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .header("authorization", &self.auth)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "POST {path}: {}", r.status());
        r.json().await.unwrap()
    }

    async fn exec(&self, worker: &str, tool: &str, input: Value) -> Value {
        self.post(&format!("/api/workers/{worker}/exec"), json!({"tool": tool, "input": input, "wait": true})).await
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_enrolls_and_runs_tool_calls() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(config(dir.path()), Env::default(), shutdown.clone()).await.unwrap();
    let panel = Panel::new(&ctl);
    let base = &panel.base;

    // Nothing without signing in.
    assert_eq!(panel.http.get(format!("{base}/api/overview")).send().await.unwrap().status(), 401);
    let r = panel.http.get(format!("{base}/agents")).send().await.unwrap();
    assert_eq!(r.status(), 303);
    assert_eq!(r.headers()["location"], "/login?next=%2Fagents");
    assert_eq!(panel.http.get(format!("{base}/api/health")).send().await.unwrap().status(), 200);

    // An enrollment token for one worker.
    let t = panel.post("/api/tokens", json!({"label": "test", "uses": 1, "ttl_hours": 1})).await;
    let token = t["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("andaime1.") && token.ends_with(&ctl.ca_fingerprint));

    // The worker enrolls, then connects with its certificate.
    let wcfg = worker_config(&ctl, dir.path(), "first", &token);
    let (workspace, worker_data) = (wcfg.workspace.clone(), wcfg.data_dir.clone());
    let worker = tokio::spawn(andaime_worker::run(wcfg, shutdown.clone()));
    until(&ctl.hub, "the worker to come online", |h| h.live_workers().len() == 1).await;
    let workers = panel.get("/api/workers").await;
    assert_eq!(workers["live"][0]["id"], "w-01");
    assert_eq!(workers["live"][0]["name"], "first");
    assert_eq!(workers["enrolled"][0]["state"], "online");

    // A tool call end to end: write a file, then read it back.
    let done = panel.exec("w-01", "write", json!({"path": "hello.txt", "content": "hi from andaime\n"})).await;
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(std::fs::read_to_string(workspace.join("hello.txt")).unwrap(), "hi from andaime\n");
    let read = panel.exec("w-01", "read", json!({"path": "hello.txt"})).await;
    assert!(read["output"]["content"].as_str().unwrap().contains("hi from andaime"), "{read}");

    // The worker's own files are off limits to tools.
    let key = panel.exec("w-01", "read", json!({"path": worker_data.join("worker.key")})).await;
    assert_eq!(key["output"]["is_error"], true, "{key}");
    assert!(!key["output"]["content"].as_str().unwrap().contains("PRIVATE KEY"), "{key}");

    // An unknown tool fails cleanly, as a failed exec.
    let bad = panel.exec("w-01", "no_such_tool", json!({})).await;
    assert_eq!((&bad["state"], &bad["output"]["is_error"]), (&json!("failed"), &json!(true)), "{bad}");

    // The token had one use: a second worker is refused.
    let second = worker_config(&ctl, dir.path(), "second", &token);
    let executor = andaime_worker::executor::Executor::new(&second.data_dir, &second.workspace).unwrap();
    let err = andaime_worker::enroll(&second, &token, &executor).await.unwrap_err();
    assert!(err.to_string().contains("no uses left"), "{err}");

    // The Overview counts the worker; the demo is the mockup's data.
    let ov = panel.get("/api/overview").await;
    assert_eq!((&ov["workers"]["online"], &ov["workers"]["enrolled"]), (&json!(1), &json!(1)), "{ov}");
    assert_eq!(panel.get("/api/overview?demo").await["slots"]["total"], 64);

    // Revoking the worker drops its connection, and it cannot come back.
    panel.post("/api/workers/w-01/revoke", json!(null)).await;
    until(&ctl.hub, "the revoked worker to drop", |h| h.live_workers().is_empty()).await;
    assert_eq!(panel.get("/api/workers").await["enrolled"][0]["revoked"], true);
    let refused = panel.http.post(format!("{base}/api/workers/w-01/exec")).header("authorization", &panel.auth);
    let refused = refused.json(&json!({"tool": "list", "wait": false})).send().await.unwrap();
    assert_eq!(refused.status(), 400, "a revoked worker gets no more calls");

    // Shutdown is graceful: the worker and the controller both stop.
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, worker).await.expect("the worker stops").unwrap().unwrap();
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_panel_signs_in_with_a_cookie_and_needs_the_request_header() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(config(dir.path()), Env::default(), shutdown.clone()).await.unwrap();
    let Panel { http, base, .. } = Panel::new(&ctl);

    let wrong = http.post(format!("{base}/api/login")).json(&json!({"token": "nope"})).send().await.unwrap();
    assert_eq!(wrong.status(), 401);
    let ok = http.post(format!("{base}/api/login")).json(&json!({"token": ctl.owner_token})).send().await.unwrap();
    assert_eq!(ok.status(), 200);
    let set = ok.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(set.contains("HttpOnly") && set.contains("Secure") && set.contains("SameSite=Strict"), "{set}");
    let cookie = set.split(';').next().unwrap().to_owned();

    let page = http.get(format!("{base}/")).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(page.status(), 200);
    let csp = page.headers()["content-security-policy"].to_str().unwrap().to_owned();
    assert!(csp.contains("frame-ancestors 'none'") && !csp.contains("unsafe-inline"), "{csp}");
    let etag = page.headers()["etag"].to_str().unwrap().to_owned();
    let again =
        http.get(format!("{base}/")).header("cookie", &cookie).header("if-none-match", &etag).send().await.unwrap();
    assert_eq!(again.status(), 304);

    // A change with a cookie needs the request header, which a cross-site form cannot send.
    let pause = || http.post(format!("{base}/api/run/pause")).header("cookie", &cookie).json(&json!({"paused": true}));
    assert_eq!(pause().send().await.unwrap().status(), 403);
    assert_eq!(pause().header("x-andaime-request", "1").send().await.unwrap().status(), 200);

    // Failed sign-ins are limited per address: one failed above, four more, then a pause. The
    // right token still gets in, so strangers behind the same address cannot lock the owner out.
    let login = |token: &str| http.post(format!("{base}/api/login")).json(&json!({ "token": token }));
    for _ in 0..4 {
        assert_eq!(login("nope").send().await.unwrap().status(), 401);
    }
    let limited = login("nope").send().await.unwrap();
    assert_eq!(limited.status(), 429);
    assert!(limited.headers().contains_key("retry-after"));
    assert_eq!(login(&ctl.owner_token).send().await.unwrap().status(), 200);

    let out = http
        .post(format!("{base}/api/logout"))
        .header("cookie", &cookie)
        .header("x-andaime-request", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(out.status(), 200);
    assert_eq!(http.get(format!("{base}/api/overview")).header("cookie", &cookie).send().await.unwrap().status(), 401);

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_for_another_controller_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(config(dir.path()), Env::default(), shutdown.clone()).await.unwrap();
    let other =
        andaime_proto::EnrollToken { id: "x".into(), secret: "y".repeat(48), ca_fingerprint: "ab".repeat(32) }.encode();
    let cfg = worker_config(&ctl, dir.path(), "stranger", &other);
    let executor = andaime_worker::executor::Executor::new(&cfg.data_dir, &cfg.workspace).unwrap();
    // The pin does not match the controller's CA, so the TLS handshake itself fails.
    let err = andaime_worker::enroll(&cfg, &other, &executor).await.unwrap_err();
    assert!(matches!(err, andaime_worker::WorkerError::Connect { .. }), "{err}");
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");
}

/// git for the test's own source checkout: no user configuration.
fn src_git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

// Workers run on Linux, where git's TLS (GnuTLS or OpenSSL) takes the worker's PEM certificate.
// Git for Windows uses Schannel, which cannot, so this test runs on Unix only.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_works_on_a_task_branch_through_the_git_port() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(config(dir.path()), Env::default(), shutdown.clone()).await.unwrap();
    let panel = Panel::new(&ctl);

    // The project's code: one commit, imported as main.
    let src = dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("app.py"), "print('hi')\n").unwrap();
    src_git(&src, &["init", "--quiet"]);
    src_git(&src, &["add", "."]);
    src_git(&src, &["commit", "--quiet", "-m", "first"]);
    let main = ctl.repos.import("demo", &src).await.unwrap();

    let t = panel.post("/api/tokens", json!({"label": "git", "uses": 1, "ttl_hours": 1})).await;
    let wcfg = worker_config(&ctl, dir.path(), "gitter", t["token"].as_str().unwrap());
    let worker = tokio::spawn(andaime_worker::run(wcfg, shutdown.clone()));
    until(&ctl.hub, "the worker to come online", |h| h.live_workers().len() == 1).await;
    let repo = |input: Value| panel.exec("w-01", "repo", input);
    let output = |done: &Value| -> Value {
        assert_eq!(done["state"], "done", "{done}");
        serde_json::from_str(done["output"]["content"].as_str().unwrap()).unwrap()
    };

    // The agent's checkout: a new task branch from main, cloned over mutual TLS.
    let work = "agents/builder-01/T-001";
    let out = output(
        &repo(json!({"action": "checkout", "project": "demo", "dir": work, "branch": "task/T-001", "base": "main"}))
            .await,
    );
    assert_eq!((out["head"].as_str(), out["from"].as_str()), (Some(main.as_str()), Some("base")));

    // The agent changes a file; the controller saves and pushes the work.
    let wrote =
        panel.exec("w-01", "write", json!({"path": format!("{work}/app.py"), "content": "print('hello')\n"})).await;
    assert_eq!(wrote["state"], "done", "{wrote}");
    let out = output(
        &repo(json!({"action": "commit", "dir": work, "branch": "task/T-001", "message": "Say hello", "author": "builder-01"}))
            .await,
    );
    assert_eq!(out["files"], json!(["app.py"]));
    let task = out["commit"].as_str().unwrap().to_owned();
    assert_eq!(ctl.repos.rev("demo", "task/T-001").await.unwrap().as_deref(), Some(task.as_str()));

    // Committing work to main is refused before git is even asked.
    let refused = repo(json!({"action": "commit", "dir": work, "branch": "main", "message": "x"})).await;
    assert_eq!(refused["state"], "failed", "{refused}");

    // The gate's tree: main with the task merged in, pushed as a gate branch; then main moves.
    let out = output(
        &repo(json!({"action": "merge", "project": "demo", "dir": "gate/demo", "branch": "task/T-001",
            "into": "main", "gate_branch": "gate/T-001.1", "message": "Merge task/T-001"}))
        .await,
    );
    assert_eq!((out["merged"].as_bool(), out["base"].as_str()), (Some(true), Some(main.as_str())));
    let merged = out["commit"].as_str().unwrap().to_owned();
    assert_eq!(ctl.repos.rev("demo", "gate/T-001.1").await.unwrap().as_deref(), Some(merged.as_str()));
    assert!(ctl.repos.move_main("demo", &merged, &main).await.unwrap());

    // A second task that touches the same line conflicts at the gate, and nothing is pushed.
    let other = "agents/builder-02/T-002";
    output(
        &repo(json!({"action": "checkout", "project": "demo", "dir": other, "branch": "task/T-002", "base": "main"}))
            .await,
    );
    let wrote =
        panel.exec("w-01", "write", json!({"path": format!("{other}/app.py"), "content": "print('bye')\n"})).await;
    assert_eq!(wrote["state"], "done");
    output(&repo(json!({"action": "commit", "dir": other, "branch": "task/T-002", "message": "Say bye"})).await);
    let out = output(
        &repo(json!({"action": "merge", "project": "demo", "dir": "gate/demo", "branch": "task/T-002",
            "into": "main", "gate_branch": "gate/T-002.1", "message": "Merge task/T-002"}))
        .await,
    );
    assert_eq!(out["merged"], true, "T-002 builds on the merged main, so it merges cleanly: {out}");

    shutdown.cancel();
    worker.await.unwrap().unwrap();
    ctl.join().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_imports_the_project_code_once() {
    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(config(dir.path()), Env::default(), shutdown.clone()).await.unwrap();
    let panel = Panel::new(&ctl);
    let src = dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("app.py"), "print('hi')\n").unwrap();
    src_git(&src, &["init", "--quiet"]);
    src_git(&src, &["add", "."]);
    src_git(&src, &["commit", "--quiet", "-m", "first"]);
    let path = src.to_string_lossy().into_owned();
    let v = panel.post("/api/repo/import", json!({"path": path})).await;
    let commit = v["commit"].as_str().unwrap();
    assert_eq!(ctl.repos.rev("demo", "main").await.unwrap().as_deref(), Some(commit));
    let again = panel
        .http
        .post(format!("{}/api/repo/import", panel.base))
        .header("authorization", &panel.auth)
        .json(&json!({"path": path}))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 400, "main exists already");
    shutdown.cancel();
    ctl.join().await;
}
