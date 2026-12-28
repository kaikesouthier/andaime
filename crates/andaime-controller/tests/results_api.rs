//! What a project shows of its own work, from the files on its main to the panel's API: its
//! numbers in `docs/progress.json`, what it found in `docs/findings`, who may read them, and the
//! stamp in the Overview by which an open page knows that they changed.
//!
//! Nothing here sleeps for a fixed time: what follows main is asked for again until it is there.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::git::Repos;
use andaime_store::{GlobalRole, NewUser, Store};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(60);

fn config(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.controller.data_dir = dir.join("data");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.panel_tls = false;
    cfg.project.name = "checks".into();
    cfg.validated().unwrap()
}

/// A controller, its panel's API, and the files of the project's main.
struct Rig {
    ctl: Controller,
    shutdown: CancellationToken,
    http: reqwest::Client,
    base: String,
    /// The project's repository, and a folder with the files of its main.
    repo: PathBuf,
    files: PathBuf,
}

impl Rig {
    async fn start(dir: &Path) -> Self {
        let shutdown = CancellationToken::new();
        let ctl = andaime_controller::start(config(dir), Env::default(), shutdown.clone()).await.unwrap();
        let repo = Repos::new(&dir.join("data")).unwrap().init("checks").await.unwrap();
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{}", ctl.panel_addr.port());
        Self { ctl, shutdown, http, base, repo, files }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(PATIENCE, self.ctl.join()).await.unwrap();
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&self.repo)
            .arg("--work-tree")
            .arg(&self.files)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org", "-c", "core.autocrlf=false"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_INDEX_FILE", self.files.with_extension("index"))
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// Lands `text` at `file` as the task `task`; no text takes the file away.
    fn land(&self, task: &str, file: &str, text: Option<&str>) {
        let path = self.files.join(file);
        match text {
            Some(text) => {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            None => std::fs::remove_file(path).unwrap(),
        }
        self.git(&["add", "-A", "."]);
        self.git(&["commit", "-q", "-m", &format!("Merge task/{task}: Count again")]);
    }

    async fn get_as(&self, path: &str, cookie: Option<&str>) -> (u16, Value) {
        let asked = self.http.get(format!("{}{path}", self.base));
        let asked = match cookie {
            Some(cookie) => asked.header("cookie", cookie),
            None => asked.bearer_auth(&self.ctl.owner_token),
        };
        let answer = asked.send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap_or(Value::Null))
    }

    async fn ok(&self, path: &str) -> Value {
        let (status, value) = self.get_as(path, None).await;
        assert_eq!(status, 200, "GET {path}: {value}");
        value
    }

    /// The Overview's stamp once it is another than `before`.
    async fn stamp_after(&self, before: &Value) -> Value {
        let since = Instant::now();
        loop {
            let now = self.ok("/api/overview").await["results"].clone();
            if now != *before {
                return now;
            }
            assert!(since.elapsed() < PATIENCE, "the Overview still says {before}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

async fn member(store: &Store, name: &str) -> String {
    let user = NewUser {
        id: name,
        username: name,
        display_name: name,
        email: None,
        global_role: GlobalRole::Member,
        metadata: "{}",
    };
    store.create_user(user).await.unwrap();
    let cookie = format!("{name}-cookie");
    store.create_session_for_user(name, &cookie, Duration::from_secs(600), "password", "password").await.unwrap();
    format!("andaime_session={cookie}")
}

fn counted(ready: u32) -> String {
    json!({
        "version": 1, "title": "<b>Checks</b>", "measured": "2026-12-01",
        "numbers": [{"label": "Ready", "value": ready, "of": 50, "target": 50}],
        "bars": [{"label": "Mail", "good": 7, "bad": 1}],
    })
    .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_numbers_follow_main_and_a_bad_file_does_not_take_them_away() {
    let dir = tempfile::tempdir().unwrap();
    let rig = Rig::start(dir.path()).await;
    let none = rig.ok("/api/overview").await["results"].clone();
    assert_eq!(none, Value::Null, "a project without the files has nothing to show");
    for page in ["progress", "findings"] {
        let (status, said) = rig.get_as(&format!("/api/projects/checks/{page}"), None).await;
        assert!(status == 404 && said["error"].as_str().unwrap().contains("docs/"), "{status} {said}");
    }

    rig.land("T-001", "docs/progress.json", Some(&counted(12)));
    let first = rig.stamp_after(&none).await;
    assert!(first["progress"].is_string() && first["findings"].is_null(), "{first}");
    let page = rig.ok("/api/projects/checks/progress").await;
    assert_eq!((&page["file"], &page["unread"]), (&json!("docs/progress.json"), &Value::Null));
    let present = &page["present"];
    assert_eq!((&present["title"], &present["landing"]["task"]), (&json!("<b>Checks</b>"), &json!("T-001")));
    assert_eq!(present["numbers"][0], json!({"label": "Ready", "value": 12.0, "of": 50.0, "target": 50.0}));
    assert_eq!(present["bars"][0], json!({"label": "Mail", "good": 7, "bad": 1, "open": 0}));

    rig.land("T-002", "docs/progress.json", Some(&counted(30)));
    let second = rig.stamp_after(&first).await;
    rig.land("T-003", "docs/progress.json", Some(r#"{"version": 1, "titel": "Checks"}"#));
    let third = rig.stamp_after(&second).await;
    let page = rig.ok("/api/progress?project=checks").await;
    assert_eq!(page["present"]["numbers"][0]["value"], 30.0, "the last good ones");
    assert_eq!(page["unread"]["since"]["task"], "T-003");
    assert!(page["unread"]["why"].as_str().unwrap().contains("titel"), "{page}");
    let values: Vec<_> = page["history"].as_array().unwrap().iter().map(|point| point["values"][0].clone()).collect();
    assert_eq!(values, [12.0, 30.0]);

    rig.land("T-004", "docs/progress.json", None);
    assert_eq!(rig.stamp_after(&third).await, Value::Null);
    assert_eq!(rig.get_as("/api/projects/checks/progress", None).await.0, 404);

    // Only git keeps them, so another start of the controller reads the same.
    rig.land("T-005", "docs/progress.json", Some(&counted(41)));
    rig.stop().await;
    let rig = Rig::start(dir.path()).await;
    let page = rig.ok("/api/projects/checks/progress").await;
    assert_eq!((&page["present"]["numbers"][0]["value"], page["history"].as_array().unwrap().len()), (&json!(41.0), 3));
    rig.stop().await;
}

const FOUND: &str = r#"{"id":"a","title":"Reads <img src=x onerror=alert(1)>","group":"Mail","result":"broken","state":"confirmed","how":["seen twice"],"links":["https://example.org/a"],"at":"2026-12-02","seen":{"count":120,"of":"model","noun":"devices","query":"port:25 \"x\"","at":"2026-12-02"}}
{"id":"b","title":"Writes","group":"Mail","result":"holds","state":"confirmed","at":"2026-12-03","seen":{"count":120,"of":"model","query":"port:25 \"x\"","at":"2026-12-02"}}
{"id":"c","title":"Runs","group":"Web","state":"found","at":"2026-12-04","links":["javascript:alert(1)"]}
{"id":"d","title":"Stops","group":"Web","state":"disputed","at":"2026-12-05"}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_findings_are_listed_searched_and_marked_when_new() {
    let dir = tempfile::tempdir().unwrap();
    let rig = Rig::start(dir.path()).await;
    rig.land("T-001", "docs/findings/one.jsonl", Some(FOUND));
    let first = rig.stamp_after(&Value::Null).await;
    assert!(first["findings"].is_string() && first["progress"].is_null(), "{first}");
    let list = async |query: &str| rig.ok(&format!("/api/projects/checks/findings{query}")).await;
    let ids = |page: &Value| -> Vec<String> {
        page["list"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap().to_owned()).collect()
    };

    let all = list("").await;
    assert_eq!(ids(&all), ["d", "b", "a"], "the newest first");
    assert_eq!(all["states"], json!({"found": 1, "confirmed": 1, "disputed": 1, "withdrawn": 0}));
    assert_eq!((&all["list"][1]["state"], &all["list"][1]["claimed"]), (&json!("found"), &json!(true)));
    assert_eq!((&all["faults"], &all["told"][0]["line"]), (&json!(1), &json!(3)), "a link that is none: {all}");
    assert_eq!(all["list"][2]["title"], "Reads <img src=x onerror=alert(1)>", "it is text and stays as it was written");
    assert_eq!(all["list"][2]["asked"], 2);

    assert_eq!(ids(&list("?state=confirmed").await), ["a"]);
    assert_eq!(ids(&list("?group=Mail&result=holds").await), ["b"]);
    assert_eq!(ids(&list("?q=ONERROR%20mail").await), ["a"]);
    assert_eq!(ids(&list("?question=port%3A25%20%22x%22&sort=seen").await).len(), 2);
    let page = list("?limit=1&offset=1").await;
    assert_eq!((ids(&page), &page["matching"], &page["total"]), (vec!["b".to_owned()], &json!(3), &json!(3)));
    assert_eq!(ids(&rig.ok("/api/findings?project=checks&state=disputed").await), ["d"]);
    for wrong in ["?state=sure", "?stat=found", "?limit=many"] {
        assert_eq!(rig.get_as(&format!("/api/projects/checks/findings{wrong}"), None).await.0, 400, "{wrong}");
    }

    let known = all["commit"].as_str().unwrap().to_owned();
    let more = r#"{"id":"e","title":"Falls","state":"found","at":"2026-12-06"}"#;
    rig.land("T-002", "docs/findings/two.jsonl", Some(more));
    rig.stamp_after(&first).await;
    let page = list(&format!("?since={known}")).await;
    assert_eq!((ids(&page), &page["news"]), (["e", "d", "b", "a"].map(str::to_owned).to_vec(), &json!(1)));
    assert_eq!((&page["list"][0]["news"], &page["list"][1]["news"]), (&json!("new"), &Value::Null));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_may_not_see_the_project_does_not_see_them_and_the_sample_needs_none() {
    let dir = tempfile::tempdir().unwrap();
    let rig = Rig::start(dir.path()).await;
    rig.land("T-001", "docs/progress.json", Some(&counted(1)));
    rig.land("T-002", "docs/findings/one.jsonl", Some(FOUND));
    rig.stamp_after(&Value::Null).await;
    let (viewer, stranger) = (member(&rig.ctl.store, "viewer").await, member(&rig.ctl.store, "stranger").await);
    let joined = rig
        .http
        .post(format!("{}/api/projects/checks/members", rig.base))
        .bearer_auth(&rig.ctl.owner_token)
        .json(&json!({"user_id": "viewer", "role": "viewer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(joined.status().as_u16(), 200);
    for page in ["progress", "findings"] {
        for path in [format!("/api/projects/checks/{page}"), format!("/api/{page}?project=checks")] {
            assert_eq!(rig.get_as(&path, Some(&viewer)).await.0, 200, "{path}");
            assert_eq!(rig.get_as(&path, Some(&stranger)).await.0, 404, "{path}: as for a project that is not there");
            assert_eq!(rig.get_as(&path, Some("andaime_session=nobody")).await.0, 401, "{path}");
        }
        assert_eq!(rig.get_as(&format!("/api/projects/none/{page}"), None).await.0, 404);
    }

    let sample = rig.ok("/api/progress?demo=1").await;
    assert_eq!(sample["history"].as_array().unwrap().len(), 12);
    let sample = rig.ok("/api/findings?demo=1&state=confirmed&limit=2").await;
    assert_eq!(
        (sample["list"].as_array().unwrap().len(), &sample["matching"], &sample["faults"]),
        (2, &json!(8), &json!(0))
    );
    rig.stop().await;
}
