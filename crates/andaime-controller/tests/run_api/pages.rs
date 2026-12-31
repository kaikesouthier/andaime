//! The pages, in the shapes the panel expects, with a run and without.

use crate::rig::{Rig, keys, sorted};
use andaime_controller::run::budget::utc_day;
use andaime_core::Usage;
use andaime_store::AgentState;
use serde_json::{Value, json};
use std::time::Duration;

const AGENT_ROW: &[&str] =
    &["id", "role", "cluster", "cluster_id", "state", "doing", "worker", "network", "turns", "task"];
const AGENT_DETAIL: &[&str] =
    &["model", "paused_reason", "status", "layers", "context_window", "last_call", "network_detail", "bad_turns"];
const TASK_ROW: &[&str] =
    &["id", "title", "cluster", "cluster_short", "kind", "state", "priority", "owner", "deps", "unblocks"];
const TASK_DETAIL: &[&str] = &[
    "description",
    "contract",
    "done_test",
    "files",
    "lease_mode",
    "reads",
    "exclusive",
    "actual_files",
    "lease_rev",
    "base_sha",
    "worktree",
    "history",
    "result",
    "tests",
    "parent",
    "helpers",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_run_the_pages_are_empty_and_changes_are_refused() {
    let rig = Rig::start(false).await;

    let agents = rig.ok("/api/agents").await;
    assert_eq!(keys(&agents), sorted(&["counts", "streams", "workers", "agents"]));
    assert_eq!(keys(&agents["counts"]), sorted(&["all", "thinking", "tool", "queued", "paused", "idle"]));
    assert_eq!((&agents["agents"], &agents["counts"]["all"]), (&json!([]), &json!(0)));
    let tasks = rig.ok("/api/tasks").await;
    assert_eq!(keys(&tasks), sorted(&["counts", "tasks", "queue", "rate", "gate"]));
    assert_eq!(keys(&tasks["counts"]), sorted(&["total", "merged", "running", "ready", "gate", "waiting", "held"]));
    assert_eq!(keys(&tasks["gate"]), sorted(&["columns", "rows", "merged_today", "sent_back_today"]));
    assert_eq!((&tasks["tasks"], &tasks["rate"]), (&json!([]), &Value::Null));
    assert_eq!(rig.ok("/api/agents?demo=1").await["agents"].as_array().unwrap().len(), 14, "the demo's sample run");
    assert_eq!(rig.ok("/api/notes?q=links").await, json!({"notes": []}));
    let status = rig.ok("/api/status").await;
    assert_eq!(
        (&status["configured"], &status["project"], &status["run"]),
        (&json!(false), &json!("demo"), &Value::Null)
    );

    assert_eq!(rig.get("/api/agents/builder-01").await.0, 404);
    assert_eq!(rig.get("/api/tasks/T-001").await.0, 404);
    let (code, body) = rig.post("/api/agents/builder-01/pause", json!(null)).await;
    assert_eq!((code, &body["error"]), (400, &json!("no run is configured")));
    rig.stop().await;
}

/// Agents that retired are history: no page counts or lists them, but who opens one still reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_that_retired_leave_the_pages_and_can_still_be_opened() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let ids = |page: &Value| -> Vec<String> {
        page["agents"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap().to_owned()).collect()
    };
    let before = rig.ok("/api/agents").await;
    let overview = rig.ok("/api/overview").await;
    let extra = rig.store.create_extra_agent(rig.ctx.run_id, "build", "builder", "builder", 5).await.unwrap().unwrap();
    assert!(ids(&rig.ok("/api/agents").await).contains(&extra));
    assert!(rig.store.retire_extra_agent(&extra).await.unwrap());

    let after = rig.ok("/api/agents").await;
    assert_eq!((ids(&after), &after["counts"]), (ids(&before), &before["counts"]));
    let now = rig.ok("/api/overview").await;
    assert_eq!(now["agents"], overview["agents"]);
    assert_eq!(now["mesh"]["agents"], overview["mesh"]["agents"]);
    assert_eq!(rig.ok(&format!("/api/agents/{extra}")).await["state"], json!("stopped"));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pages_need_a_sign_in_and_changes_need_the_request_header() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    for path in ["/api/agents", "/api/agents/builder-01", "/api/tasks", "/api/tasks/T-001", "/api/status", "/api/notes"]
    {
        let r = rig.http.get(format!("{}{path}", rig.base)).send().await.unwrap();
        assert_eq!(r.status(), 401, "{path} needs a sign-in");
    }
    let wrong = rig.http.get(format!("{}/api/agents", rig.base)).bearer_auth("nope").send().await.unwrap();
    assert_eq!(wrong.status(), 401);

    let login =
        rig.http.post(format!("{}/api/login", rig.base)).json(&json!({"token": rig.token})).send().await.unwrap();
    let cookie = login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let pause = || rig.http.post(format!("{}/api/agents/builder-01/pause", rig.base)).header("cookie", &cookie);
    assert_eq!(pause().send().await.unwrap().status(), 403, "a cookie alone cannot change anything");
    assert_eq!(rig.store.agent("builder-01").await.unwrap().unwrap().state, AgentState::Tool);
    let page = rig.http.get(format!("{}/api/agents", rig.base)).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(page.status(), 200, "but it reads");
    assert_eq!(pause().header("x-andaime-request", "1").send().await.unwrap().status(), 200);
    assert_eq!(rig.store.agent("builder-01").await.unwrap().unwrap().state, AgentState::Paused);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pages_show_the_run_in_the_contracts_shapes() {
    let rig = Rig::start(true).await;
    rig.seed().await;

    let page = rig.ok("/api/agents").await;
    assert_eq!(page["counts"], json!({"all": 2, "thinking": 0, "tool": 1, "queued": 0, "paused": 0, "idle": 1}));
    assert_eq!(page["workers"], 0);
    let builder = &page["agents"][0];
    assert_eq!(keys(builder), sorted(AGENT_ROW));
    assert_eq!(
        builder,
        &json!({"id": "builder-01", "role": "Builder", "cluster": "Store", "cluster_id": "store", "state": "tool",
                "doing": "cargo test -p shop (1m 2s)", "worker": "w-02", "network": "direct", "turns": 0,
                "task": "T-001"}),
        "busy agents come first"
    );
    let overseer = &page["agents"][1];
    assert_eq!(
        (&overseer["cluster"], &overseer["worker"], &overseer["role"]),
        (&json!("Center"), &json!("control"), &json!("Overseer"))
    );

    let detail = rig.ok("/api/agents/builder-01").await;
    assert_eq!(keys(&detail), sorted(&[AGENT_ROW, AGENT_DETAIL].concat()));
    assert_eq!((&detail["model"], &detail["context_window"]), (&json!("qwen-3.8-max"), &json!(128_000)));
    assert_eq!(keys(&detail["status"]), sorted(&["summary", "done", "next", "blockers", "confidence", "tests"]));
    assert_eq!(detail["status"]["confidence"], "medium");
    assert_eq!(detail["layers"].as_array().unwrap().len(), 5);
    assert_eq!(keys(&detail["layers"][0]), sorted(&["name", "note", "tokens"]));
    assert_eq!(detail["layers"][2]["name"], "Playbook build-web");
    assert_eq!(
        keys(&detail["last_call"]),
        sorted(&["tool", "command", "output", "exit_code", "is_error", "running", "worker", "at"])
    );
    assert_eq!(
        detail["bad_turns"],
        json!({"today": 1, "kinds": [{"label": "asked instead of acting", "n": 1}], "fixed": 1, "parked": 0})
    );
    assert_eq!(detail["network_detail"], "", "direct repeats nothing after the profile's name");
    assert_eq!(detail["paused_reason"], "");
    assert_eq!(rig.get("/api/agents/nobody").await.0, 404);

    let tasks = rig.ok("/api/tasks").await;
    assert_eq!(
        tasks["counts"],
        json!({"total": 3, "merged": 0, "running": 1, "ready": 0, "gate": 1, "waiting": 1, "held": 0})
    );
    let first = &tasks["tasks"][0];
    assert_eq!(keys(first), sorted(TASK_ROW));
    assert_eq!(
        first,
        &json!({"id": "T-001", "title": "Checkout page", "cluster": "Store", "cluster_short": "Store", "kind": "build",
                "state": "running", "priority": "normal", "owner": "builder-01", "deps": [], "unblocks": 1})
    );
    assert_eq!(tasks["tasks"][1]["deps"], json!(["T-001"]));
    assert_eq!(tasks["gate"]["columns"], json!(["Unit", "Audit lens"]));
    let row = &tasks["gate"]["rows"][0];
    assert_eq!(keys(row), sorted(&["task", "title", "checks", "result", "at", "position", "reason"]));
    assert_eq!(
        row,
        &json!({"task": "T-003", "title": "Logo", "checks": ["queued", "queued"], "result": "queued", "at": null,
                "position": 1, "reason": ""})
    );

    let task = rig.ok("/api/tasks/T-001").await;
    assert_eq!(keys(&task), sorted(&[TASK_ROW, TASK_DETAIL].concat()));
    assert_eq!((&task["worktree"], &task["files"]), (&json!("task/T-001 on w-02"), &json!(["src/**"])));
    assert_eq!(
        (
            &task["lease_mode"],
            &task["reads"],
            &task["exclusive"],
            &task["actual_files"],
            &task["lease_rev"],
            &task["base_sha"]
        ),
        (&json!("serial"), &json!([]), &json!([]), &json!([]), &json!(0), &json!(""))
    );
    assert_eq!(task["history"][0]["text"], "Claimed by builder-01");
    assert_eq!(rig.get("/api/tasks/T-404").await.0, 404);

    let status = rig.ok("/api/status").await;
    assert_eq!(
        (&status["configured"], &status["run"]["phase"], &status["run"]["paused"]),
        (&json!(true), &json!("discover"), &json!(false))
    );
    assert_eq!(status["tasks"], json!({"gate": 1, "running": 1, "waiting": 1}));
    assert_eq!(status["agents"], json!({"idle": 1, "tool": 1}));
    assert_eq!(status["gate"][0]["task"], "T-003");
    assert_eq!((&status["spend"][0]["provider"], &status["spend"][0]["state"]), (&json!("deepseek"), &json!("warn")));
    assert!(status.get("usage_by_role").is_none(), "nothing used today: left out");
    // Booked on today and the next day (UTC), so a test that runs across midnight still finds it.
    let now = andaime_store::now_ms();
    for day in [utc_day(now), utc_day(now + 86_400_000)] {
        let turn = Usage { input_tokens: 900, output_tokens: 40, cache_read_tokens: 300, ..Usage::default() };
        rig.store.add_usage(&day, "driftwood", "qwen", "worker", None, None, None, &turn).await.unwrap();
        rig.store.add_usage(&day, "driftwood", "qwen", "summary", None, None, None, &turn).await.unwrap();
        rig.store.add_usage(&day, "deepseek", "deepseek-flash", "plan", None, None, None, &turn).await.unwrap();
    }
    let status = rig.ok("/api/status").await;
    let roles: Vec<&str> =
        status["usage_by_role"].as_array().unwrap().iter().map(|r| r["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["plan", "worker", "summary"], "in the roles' order");
    assert_eq!(
        status["usage_by_role"][1],
        json!({"role": "worker", "requests": 1, "input": 900, "cached": 300, "output": 40, "dollars": null}),
        "no provider of this configuration has prices"
    );
    assert_eq!(rig.ok("/api/notes?q=anything").await, json!({"notes": []}));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workers_window_lists_the_agents_on_it() {
    use andaime_store::{EnrollOutcome, Enrollment, NewToken};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let s = &rig.store;
    assert_eq!(rig.get("/api/workers/w-02/agents").await.0, 404, "not enrolled");
    let new = NewToken { id: "t1", secret: "s", label: "", max_uses: 2, ttl: Duration::from_secs(600) };
    s.create_token(new).await.unwrap();
    let caps = json!({"os": "linux", "arch": "x86_64", "hostname": "vm", "cpus": 8, "memory_mb": 16_384,
                      "disk_free_mb": 1, "isolation": "vm", "tools": [], "labels": ["gpu"], "slots": 4});
    for name in ["vm-1", "vm-2"] {
        let req =
            Enrollment { token_id: "t1".into(), secret: "s".into(), name: name.into(), capabilities: caps.clone() };
        let outcome = s.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
        assert!(matches!(outcome, EnrollOutcome::Enrolled { .. }));
    }

    let w = rig.ok("/api/workers/w-02/agents").await;
    assert_eq!(keys(&w), sorted(&["id", "name", "state", "facts", "running", "slots", "agents"]));
    assert_eq!((&w["name"], &w["state"], &w["slots"]), (&json!("vm-2"), &json!("offline"), &json!(4)));
    assert_eq!(w["facts"], json!(["linux x86_64", "8 CPUs", "16 GB", "4 slots", "vm", "gpu"]));
    assert_eq!(
        w["agents"],
        json!([{"id": "builder-01", "role": "Builder", "state": "tool", "doing": "cargo test -p shop (1m 2s)",
                "task": "T-001", "task_title": "Checkout page", "since": null}])
    );
    s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
    assert!(rig.ok("/api/workers/w-02/agents").await["agents"][0]["since"].as_i64().unwrap() > 0);
    assert_eq!(rig.ok("/api/workers/w-01/agents").await["agents"], json!([]));

    let demo = rig.ok("/api/workers/w-01/agents?demo=1").await;
    assert_eq!((&demo["name"], &demo["state"]), (&json!("metal-01"), &json!("online")));
    assert_eq!(rig.get("/api/workers/w-99/agents?demo=1").await.0, 404);
    rig.stop().await;
}

/// The card that asks how something looks shows its pages as they are on main, and takes the owner's
/// own words with one of its answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_says_how_the_pages_look() {
    use andaime_core::{Picture, ToolOutput};
    use andaime_store::{CardKind, EnrollOutcome, Enrollment, Matter, NewCard, NewExec, NewToken, OwnerLook};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let (s, run_id) = (&rig.store, rig.ctx.run_id);
    rig.ctx.repos.init("demo").await.unwrap();
    let data = json!({"says": "The pages look finished", "kind": "approval", "steps": [{"says": "the prices"}]});
    assert_eq!(rig.post("/api/outcomes/L1", json!({"rank": 1, "data": data})).await.0, 200);
    let ask = async || {
        let asked = OwnerLook { asked: 1, ..OwnerLook::default() };
        assert!(s.set_owner_look("demo", "L1", asked).await.unwrap());
        let option = |key: &str, good: bool| {
            let action = json!({"kind": "look", "id": "L1", "good": good});
            json!({"key": key, "label": key, "consequence": "", "recommended": good, "action": action})
        };
        let card = NewCard {
            run_id,
            kind: CardKind::Decision,
            matter: Matter::Scope,
            source: "rules".into(),
            title: "Have a look: The pages look finished".into(),
            line: String::new(),
            options: json!([option("a", true), option("b", false)]),
            details: String::new(),
            waiting: String::new(),
            covers: Vec::new(),
            asks: Vec::new(),
        };
        format!("/api/decisions/D-{}", s.add_card(card).await.unwrap())
    };
    let look = async || s.outcomes("demo").await.unwrap().remove(0).data.look;
    s.create_token(NewToken { id: "t1", secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(600) })
        .await
        .unwrap();
    let (token_id, secret, name) = ("t1".into(), "s".into(), "w-01".into());
    let enrollment = Enrollment { token_id, secret, name, capabilities: json!({}) };
    let enrolled = s.enroll_worker(enrollment, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
    let EnrollOutcome::Enrolled { worker_id: worker, .. } = enrolled else { panic!("the worker enrolled") };
    for (id, by, cwd, page) in [
        ("g.1", "gate", format!("gate-main/demo/{run_id}.0.a"), "/pricing"),
        ("g.2", "gate", format!("gate-main/demo/{run_id}.1.a"), "/blog"),
        ("b.1", "builder-01", "agents/builder-01/T-1".to_owned(), "/pricing"),
    ] {
        let new = NewExec {
            id: Some(id.into()),
            worker_id: worker.clone(),
            tool: "look".into(),
            input: json!({}),
            cwd: Some(cwd),
            timeout_secs: 1,
            requested_by: by.into(),
        };
        s.create_exec(new).await.unwrap();
        let label = format!("1. {page} at 1440 px, light");
        let picture = Picture { label, file: Some(format!("{id}.jpg")), ..Picture::default() };
        s.finish_exec(id, &ToolOutput { images: vec![picture], ..ToolOutput::ok("seen") }, 1).await.unwrap();
    }

    let path = ask().await;
    let overview = rig.ok("/api/overview").await;
    assert_eq!((&overview["outcomes"]["looks"], &overview["outcomes"]["list"][0]["look"]), (&json!(1), &json!(true)));
    let card = &overview["desk"]["decisions"][0];
    assert_eq!((card["options"][0].get("words"), &card["options"][1]["words"]), (None, &json!(true)));
    let shown = card["shots"].as_array().unwrap();
    assert_eq!((shown.len(), &shown[0]["page"], &shown[0]["agent"]), (1, &json!("/pricing"), &json!("gate")));

    for (body, why) in [
        (json!({"option": "b"}), "say what to change in 1 to 2000 characters, not 0"),
        (json!({"option": "b", "text": "x".repeat(2_001)}), "not 2001"),
        (json!({"option": "a", "text": "But bigger"}), "the answer `a` takes no words"),
    ] {
        let (status, said) = rig.post(&path, body).await;
        assert!(status == 400 && said["error"].as_str().unwrap().contains(why), "{status} {said}");
    }
    assert!(look().await.is_open(), "nothing was answered");
    assert_eq!(rig.post(&path, json!({"option": "b", "text": " Bigger prices.\n"})).await.0, 200);
    assert_eq!(look().await, OwnerLook { change: "Bigger prices.".into(), ..OwnerLook::default() });
    let said = s.recent_events(5).await.unwrap().into_iter().find(|e| e.kind == "desk").unwrap();
    assert_eq!(said.detail, "Bigger prices.");

    assert_eq!(rig.post(&ask().await, json!({"option": "a"})).await.0, 200);
    assert!(look().await.yes.is_some());
    let done = rig.ok("/api/overview").await["outcomes"].clone();
    assert_eq!(
        (&done["works"], &done["looks"], &done["list"][0]["steps"][0]["ok"]),
        (&json!(1), &json!(0), &json!(true))
    );
    let path = ask().await;
    assert_eq!(rig.post("/api/outcomes/L1/state", json!({"state": "retired"})).await.0, 200);
    assert_eq!(rig.post(&path, json!({"option": "a"})).await.0, 409, "it is not asked for any more");
    rig.stop().await;
}
