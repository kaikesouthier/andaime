//! A controller that stops and starts again under a working run, and a worker that comes back
//! from an absence: what was running goes on, and what was given up ends.
//!
//! The controller is a real one with its run, its worker port and its merge gate. The worker is
//! scripted, over the real channel (mutual TLS, a WebSocket), so the tests decide when a check
//! ends and see every message. It works on the controller's own repository instead of a clone.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::git::Repos;
use andaime_core::ToolOutput;
use andaime_fake::{FakeServer, Fault, FaultKind, Reply, Rule, Script, TEST_KEY};
use andaime_pki::WorkerIdentity;
use andaime_proto::{Capabilities, ControllerMsg, PROTOCOL_VERSION, WorkerMsg};
use andaime_store::{ExecState, NewExec, NewTask, Store, TaskData, TaskState};
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(40);
const KEY_VAR: &str = "STOP_AND_RESUME_FAKE_KEY";
/// The gate's check. The worker never ends it by itself: the test does.
const CHECK: &str = "make check";
/// How long the model takes for each answer: the builder's turn keeps the stop going this long.
const MODEL_DELAY_MS: u64 = 3_000;

// ---- the controller --------------------------------------------------------------------------------

fn config(dir: &Path, run: &str) -> Config {
    let mut cfg = Config::parse(run).unwrap();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    // The scripted worker sends no heartbeat.
    cfg.controller.offline_after_secs = 600;
    cfg.validated().unwrap()
}

/// A run with one builder, whose model is at `model`, and one check in the gate.
fn run_config(model: &str) -> String {
    format!(
        r#"
        [project]
        name = "demo"
        goal = "A demo."
        review_every_mins = 60

        [[project.checks]]
        name = "check"
        command = "{CHECK}"
        timeout_secs = 300

        [[clusters]]
        id = "build"
        role = "builder"
        agents = 1

        [providers.bulk]
        base_url = "{model}"
        api_key_env = "{KEY_VAR}"
        model = "fake-large"
        streams = 4
        context_window = 32000
        max_tokens = 4096

        [roles]
        worker = {{ provider = "bulk", model = "fake-large" }}
        "#
    )
}

async fn start(cfg: Config) -> (Controller, CancellationToken) {
    let shutdown = CancellationToken::new();
    let env = Env::new(HashMap::from([(KEY_VAR.to_owned(), TEST_KEY.to_owned())]));
    (andaime_controller::start(cfg, env, shutdown.clone()).await.unwrap(), shutdown)
}

/// Enrolls a worker, as its first start does, for its identity.
async fn enroll(ctl: &Controller, dir: &Path) -> WorkerIdentity {
    let http = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_only([reqwest::Certificate::from_pem(ctl.ca_pem.as_bytes()).unwrap()])
        .build()
        .unwrap();
    let answer: Value = http
        .post(format!("https://127.0.0.1:{}/api/tokens", ctl.panel_addr.port()))
        .bearer_auth(&ctl.owner_token)
        .json(&json!({"uses": 1, "ttl_hours": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = answer["token"].as_str().unwrap().to_owned();
    let cfg = andaime_worker::WorkerConfig {
        controller: format!("127.0.0.1:{}", ctl.worker_addr.port()),
        token: Some(token.clone()),
        data_dir: dir.join("worker/data"),
        workspace: dir.join("worker/workspace"),
        name: "scripted".into(),
        labels: vec![],
        slots: 4,
        services_port: 0,
    };
    let executor = andaime_worker::executor::Executor::new(&cfg.data_dir, &cfg.workspace).unwrap();
    andaime_worker::enroll(&cfg, &token, &executor).await.unwrap()
}

/// Waits until `ok` holds. What it asks about changes in the store, which sends no events.
async fn until(what: &str, ok: impl AsyncFn() -> bool) {
    let wait = async {
        while !ok().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

// ---- the repository ---------------------------------------------------------------------------------

/// The controller's bare repository of `demo`. Commits are written with `git fast-import`, one
/// process for all of them: each git process is slow on a busy Windows machine.
#[derive(Clone)]
struct Bare(PathBuf);

impl Bare {
    fn git(&self, args: &[&str], input: &str) -> String {
        let mut child = std::process::Command::new("git")
            .current_dir(&self.0)
            .env("GIT_CONFIG_GLOBAL", self.0.join("no-config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// The commits of `branches`.
    fn heads<const N: usize>(&self, branches: [&str; N]) -> [String; N] {
        let refs = branches.map(|b| format!("refs/heads/{b}"));
        let args: Vec<&str> = std::iter::once("rev-parse").chain(refs.iter().map(String::as_str)).collect();
        let out = self.git(&args, "");
        let commits: Vec<String> = out.lines().map(str::to_owned).collect();
        commits.try_into().unwrap()
    }

    /// `branch`, which adds [`WORK`], merged into main as `gate_branch`, as the worker's merge
    /// does: main and the merge.
    fn merge(&self, branch: &str, gate_branch: &str) -> (String, String) {
        let parents = format!("from refs/heads/main^0\nmerge refs/heads/{branch}^0\n");
        self.git(&["fast-import", "--quiet"], &commit(gate_branch, &parents, WORK));
        let [main, merge] = self.heads(["main", gate_branch]);
        (main, merge)
    }
}

/// The file T-001 adds.
const WORK: &str = "z.txt";

/// A commit on `branch` that adds `file`, for `git fast-import`.
fn commit(branch: &str, parents: &str, file: &str) -> String {
    format!(
        "commit refs/heads/{branch}\ncommitter t <t@example.invalid> 1700000000 +0000\ndata 4\nwork\n{parents}\
         M 100644 inline {file}\ndata 5\ntext\n\n"
    )
}

/// Project `demo` before its controller starts: T-001 is finished and in the gate, T-002 is
/// free for the builder.
async fn seed(data_dir: &Path) -> Bare {
    let bare = Bare(Repos::new(data_dir).unwrap().path("demo").unwrap());
    std::fs::create_dir_all(&bare.0).unwrap();
    bare.git(&["init", "--quiet", "--bare", "--initial-branch", "main"], "");
    let task = commit("task/T-001", "from refs/heads/main\n", WORK);
    bare.git(&["fast-import", "--quiet"], &(commit("main", "", "app.py") + &task));

    let store = Store::open(&data_dir.join("andaime.db")).await.unwrap();
    let run = store.current_run("demo").await.unwrap().id;
    // Each has its own file: tasks that may touch the same ones wait for each other.
    let data =
        |file: &str| TaskData { files: vec![file.to_owned()], done_test: "make test".into(), ..TaskData::default() };
    let new = |key: &str, file: &str| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: vec![],
        data: data(file),
    };
    store.add_tasks(run, vec![new("a", WORK), new("b", "b.txt")]).await.unwrap().unwrap();
    let claimed = TaskData { branch: "task/T-001".into(), ..data(WORK) };
    assert!(store.claim_task("T-001", "builder-09", claimed).await.unwrap());
    store.gate_enter(run, "T-001").await.unwrap();
    store.close().await;
    bare
}

// ---- the scripted worker -----------------------------------------------------------------------------

type Tls = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

/// What the controller sent the worker, over all its connections.
#[derive(Default)]
struct Seen {
    /// Calls as (id, tool, input).
    calls: Vec<(String, String, Value)>,
    cancelled: Vec<String>,
}

impl Seen {
    /// The ids of the check's calls.
    fn checks(&self) -> Vec<String> {
        self.calls.iter().filter(|(_, _, input)| input["command"] == CHECK).map(|(id, ..)| id.clone()).collect()
    }

    /// The ids of the calls, sorted. One made as the worker connects may arrive twice, which is
    /// harmless: a worker answers a known id from its journal.
    fn ids(&self) -> Vec<&str> {
        let ids: BTreeSet<&str> = self.calls.iter().map(|(id, ..)| id.as_str()).collect();
        ids.into_iter().collect()
    }

    fn actions(&self, action: &str) -> usize {
        self.calls.iter().filter(|(_, _, input)| input["action"] == action).count()
    }
}

/// One connection of the scripted worker, open until the controller closes it.
struct Session {
    seen: Arc<Mutex<Seen>>,
    say: mpsc::UnboundedSender<WorkerMsg>,
    ended: tokio::task::JoinHandle<()>,
}

impl Session {
    /// Connects as `who`, still running the calls in `running`.
    async fn open(
        ctl: &Controller,
        who: &WorkerIdentity,
        running: &[&str],
        seen: &Arc<Mutex<Seen>>,
        bare: Option<Bare>,
    ) -> Self {
        let port = ctl.worker_addr.port();
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let name = ServerName::try_from(andaime_pki::CONTROLLER_NAME).unwrap();
        let mut tls: Tls =
            tokio_rustls::TlsConnector::from(who.client_config().unwrap()).connect(name, tcp).await.unwrap();
        let path = andaime_proto::CONTROL_PATH;
        let ask = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        tls.write_all(ask.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(tls.read_u8().await.unwrap());
        }
        assert!(head.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
        let tools = ["repo", "shell", "read", "write", "edit", "list", "search"];
        let hello = WorkerMsg::Hello {
            protocol: PROTOCOL_VERSION,
            version: "test".into(),
            name: "scripted".into(),
            capabilities: Capabilities {
                tools: tools.map(str::to_owned).to_vec(),
                slots: 4,
                ..Capabilities::default()
            },
            running: running.iter().map(|id| (*id).to_owned()).collect(),
        };
        let (mut read, mut write) = tokio::io::split(tls);
        let (say, mut said) = mpsc::unbounded_channel::<WorkerMsg>();
        tokio::spawn(async move {
            while let Some(msg) = said.recv().await {
                if write.write_all(&frame(&msg.to_json().unwrap())).await.is_err() {
                    return;
                }
            }
        });
        say.send(hello).unwrap();
        let ended = tokio::spawn({
            let (seen, say) = (Arc::clone(seen), say.clone());
            async move {
                while let Some(text) = next_text(&mut read).await {
                    match ControllerMsg::from_json(&text).unwrap() {
                        ControllerMsg::Exec { exec_id, tool, input, cwd, .. } => {
                            let output = answer(bare.as_ref(), &tool, &input, cwd.as_deref());
                            seen.lock().unwrap().calls.push((exec_id.clone(), tool, input));
                            if let Some(output) = output {
                                let _ = say.send(WorkerMsg::ExecDone { exec_id, output, duration_ms: 1 });
                            }
                        }
                        ControllerMsg::Cancel { exec_id } => seen.lock().unwrap().cancelled.push(exec_id),
                        _ => {}
                    }
                }
            }
        });
        Self { seen: Arc::clone(seen), say, ended }
    }

    fn done(&self, exec_id: &str, output: ToolOutput) {
        self.say.send(WorkerMsg::ExecDone { exec_id: exec_id.to_owned(), output, duration_ms: 1 }).unwrap();
    }

    /// Waits until what the controller sent satisfies `ok`.
    async fn saw(&self, what: &str, ok: impl Fn(&Seen) -> bool) {
        until(what, async || ok(&self.seen.lock().unwrap())).await;
    }
}

/// A command that passed, with a test count the gate can read.
fn passed() -> ToolOutput {
    let log = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
               [exit code: 0]";
    ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
}

/// The scripted worker's answer to one call; `None` for the check, which goes on running.
fn answer(bare: Option<&Bare>, tool: &str, input: &Value, cwd: Option<&str>) -> Option<ToolOutput> {
    let text = |key: &str| input[key].as_str().unwrap_or_default();
    let unknown = || ToolOutput::error("Error: bad repo input: unknown variant");
    Some(match (tool, text("action")) {
        ("repo", "merge") => {
            let Some(bare) = bare else { return Some(unknown()) };
            let (base, commit) = bare.merge(text("branch"), text("gate_branch"));
            ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
        }
        ("repo", "checkout") => {
            let head = bare.map(|b| b.heads(["main"]).concat()).unwrap_or_default();
            let (dir, branch) = (text("dir"), text("branch"));
            ToolOutput::ok(
                json!({"dir": dir, "branch": branch, "head": head, "from": "base", "clean": true}).to_string(),
            )
        }
        ("repo", "diff") => {
            ToolOutput::ok(json!({"files": [WORK], "stat": "", "patch": "+z", "truncated": false}).to_string())
        }
        ("repo", _) => unknown(),
        ("shell", _) if text("command") == CHECK => return None,
        ("shell", _) if text("command") == "pwd" => ToolOutput::ok(format!("/work/{}\n", cwd.unwrap_or_default())),
        ("shell", _) => passed(),
        _ => ToolOutput::ok("app.py"),
    })
}

/// `text` as one masked WebSocket frame, as a client sends it.
fn frame(text: &str) -> Vec<u8> {
    let mask = [7u8, 1, 9, 3];
    let mut out = vec![0x81];
    match u16::try_from(text.len()) {
        Ok(n) if n < 126 => out.push(0x80 | u8::try_from(n).unwrap()),
        Ok(n) => {
            out.push(0x80 | 126);
            out.extend(n.to_be_bytes());
        }
        Err(_) => {
            out.push(0x80 | 127);
            out.extend(u64::try_from(text.len()).unwrap().to_be_bytes());
        }
    }
    out.extend(mask);
    out.extend(text.bytes().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
    out
}

/// The next text frame; `None` once the controller has closed the connection.
async fn next_text(s: &mut (impl AsyncReadExt + Unpin)) -> Option<String> {
    loop {
        let op = s.read_u8().await.ok()? & 0x0f;
        let len = match s.read_u8().await.ok()? & 0x7f {
            126 => u64::from(s.read_u16().await.ok()?),
            127 => s.read_u64().await.ok()?,
            n => u64::from(n),
        };
        let mut payload = vec![0u8; usize::try_from(len).unwrap()];
        s.read_exact(&mut payload).await.ok()?;
        match op {
            1 => return Some(String::from_utf8(payload).unwrap()),
            8 => return None,
            _ => {}
        }
    }
}

// ---- the tests ---------------------------------------------------------------------------------------

/// The controller stops while the gate's check runs on a worker and the builder waits for its
/// model. The stop lasts as long as the builder's turn, and the workers are there to its end: the
/// check is not given up, and the next start takes the result it got meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gate_check_running_at_a_stop_is_finished_by_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut rule = Rule::new("builder").reply(Reply::call("list", json!({"path": "."})));
    rule = rule.fault(Fault { delay_ms: Some(MODEL_DELAY_MS), ..Fault::new(FaultKind::SlowFirstToken) }.every(1));
    let (_, model) = FakeServer::start(Script { rules: vec![rule], ..Script::default() }).await.unwrap();
    let cfg = config(dir.path(), &run_config(&model.base_url()));
    let data_dir = cfg.controller.data_dir.clone();
    let bare = seed(&data_dir).await;

    let (ctl, shutdown) = start(cfg.clone()).await;
    let who = enroll(&ctl, dir.path()).await;
    let seen = Arc::new(Mutex::new(Seen::default()));
    let worker = Session::open(&ctl, &who, &[], &seen, Some(bare.clone())).await;
    worker.saw("the gate's check to run", |s| s.checks().len() == 1).await;
    until("the builder to wait for its model", async || model.stats().in_flight > 0).await;

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");
    worker.ended.await.unwrap();
    let check = {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.cancelled, Vec::<String>::new(), "the stop gave a call up");
        seen.checks()[0].clone()
    };
    let store = Store::open(&data_dir.join("andaime.db")).await.unwrap();
    let row = store.exec(&check).await.unwrap().unwrap();
    assert_eq!((row.state, row.requested_by.as_str()), (ExecState::Sent, "gate"), "{row:?}");
    store.close().await;

    // The next start; the worker is back a little later, the check done meanwhile.
    let (ctl, shutdown) = start(cfg).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let worker = Session::open(&ctl, &who, &[&check], &seen, Some(bare)).await;
    worker.done(&check, passed());
    let store = ctl.store.clone();
    until("the task to merge", async || store.task("T-001").await.unwrap().unwrap().state == TaskState::Merged).await;
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.checks(), [check], "the check was asked for once, before the stop");
        assert_eq!(seen.actions("merge"), 1, "and so was its merge");
    }
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops again");
}

/// A call given up while its worker is away is cancelled when the worker comes back; one still
/// waited for is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_given_up_while_its_worker_was_away_is_cancelled_when_it_returns() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(config(dir.path(), "")).await;
    let who = enroll(&ctl, dir.path()).await;
    let seen = Arc::new(Mutex::new(Seen::default()));
    let worker = Session::open(&ctl, &who, &[], &seen, None).await;
    let call = |id: &str| NewExec {
        id: Some(id.into()),
        worker_id: who.worker_id.clone(),
        tool: "shell".into(),
        input: json!({"command": CHECK}),
        cwd: None,
        timeout_secs: 600,
        requested_by: "gate".into(),
    };
    for id in ["gate.given-up", "gate.expired", "gate.waited-for"] {
        ctl.hub.exec(call(id)).await.unwrap();
    }
    worker.saw("the calls to arrive", |s| s.ids().len() == 3).await;

    // The connection breaks. Nobody waits for two of the calls any more.
    ctl.hub.reap(Duration::ZERO);
    worker.ended.await.unwrap();
    until("the worker to be away", async || ctl.hub.live_workers().is_empty()).await;
    ctl.hub.abandon_exec("gate.given-up", "the gate moved on").await.unwrap();
    ctl.hub.cancel_exec("gate.expired").await.unwrap();
    assert_eq!(seen.lock().unwrap().cancelled, Vec::<String>::new(), "it is not there to hear it");

    let seen = Arc::new(Mutex::new(Seen::default()));
    let running = ["gate.given-up", "gate.waited-for", "gate.expired"];
    let worker = Session::open(&ctl, &who, &running, &seen, None).await;
    worker.saw("the two cancels", |s| s.cancelled.len() >= 2).await;
    // The worker's answer to a cancelled call changes nothing, and the other call goes on.
    worker.done("gate.given-up", ToolOutput::error("Error: cancelled"));
    worker.done("gate.waited-for", passed());
    let store = ctl.store.clone();
    until("the call that was waited for", async || {
        store.exec("gate.waited-for").await.unwrap().unwrap().state == ExecState::Done
    })
    .await;
    assert_eq!(seen.lock().unwrap().cancelled, ["gate.given-up", "gate.expired"]);
    let given_up = store.exec("gate.given-up").await.unwrap().unwrap();
    assert!(given_up.output.unwrap().content.contains("the gate moved on"));
    assert_eq!(seen.lock().unwrap().ids(), Vec::<&str>::new(), "what it still runs is not sent again");

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");
}
