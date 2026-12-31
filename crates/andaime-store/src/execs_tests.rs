use super::looks::{LAST_LOOK_OF, LOOKS_IN, LOOKS_THAT_SHOWED, NEWEST_LOOKS};
use super::session::{FILES_READ, SESSION_CALLS};
use super::*;
use crate::testing::store;
use crate::workers::tests::enrolled;
use crate::{REVOKED_EXEC_REASON, Sql, now_ms};
use andaime_core::Picture;
use serde_json::json;

fn new_exec(worker_id: &str) -> NewExec {
    NewExec {
        id: None,
        worker_id: worker_id.into(),
        tool: "shell".into(),
        input: json!({"command": "uname"}),
        cwd: None,
        timeout_secs: 60,
        requested_by: "owner".into(),
    }
}

/// With the index of the states, each of these read every finished call of the file: seconds on a
/// file with some hundred thousand, and every agent that finished a page asked.
#[tokio::test]
async fn no_search_of_calls_reads_them_all() {
    let (_d, s) = store().await;
    enrolled(&s, "a").await;
    s.db.write(|c| {
            c.execute_batch(
                "WITH RECURSIVE n (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 9999)
                 INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at, done_at)
                 SELECT 'b-' || (i % 40) || '.' || (i / 400) || '.' || i || '.0', (SELECT id FROM workers),
                        CASE WHEN i % 100 = 0 THEN 'look' ELSE 'read' END, '{}', 60, 'done', 'b-' || (i % 40), i, i FROM n;",
            )
            .ctx("fill")
        })
        .await
        .unwrap();
    s.optimize().await.unwrap();
    let ids = "INDEX sqlite_autoindex_execs_1 (id>? AND id<?)";
    let looks = "INDEX execs_looks (created_at>?)";
    let by = "INDEX execs_looks_by (requested_by=? AND created_at>?)";
    // From the index alone: the rows of calls are long.
    let agents = "COVERING INDEX execs_looks_by (requested_by=?)";
    let gate = "COVERING INDEX execs_looks_by (requested_by=? AND created_at>?)";
    for (sql, want) in [
        (SESSION_CALLS, ids),
        (FILES_READ, ids),
        (LAST_LOOK_OF, looks),
        (LOOKS_THAT_SHOWED, by),
        (NEWEST_LOOKS, agents),
        (LOOKS_IN, gate),
    ] {
        let plan =
            s.db.read(move |c| {
                let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).ctx("prepare")?;
                let mut rows = st.raw_query();
                let mut plan = Vec::new();
                while let Some(r) = rows.next().ctx("explain")? {
                    plan.push(r.get::<_, String>(3).ctx("read a step")?);
                }
                Ok(plan.join("\n"))
            })
            .await
            .unwrap();
        assert!(plan.contains(want), "{sql}\n{plan}");
    }
}

/// A call that goes out at once is stored as sent in one write, and is then like any other.
#[tokio::test]
async fn a_call_that_goes_out_at_once_is_stored_as_sent() {
    let (_d, s) = store().await;
    let (a, b) = (enrolled(&s, "a").await, enrolled(&s, "b").await);
    let named = |id: &str| NewExec { id: Some(id.into()), ..new_exec(&a) };
    let (row, new) = s.create_sent_exec(named("b-1.1.1.0"), None).await.unwrap();
    assert!(new && row.state == ExecState::Sent && row.sent_at.is_some());
    assert_eq!(s.exec("b-1.1.1.0").await.unwrap().unwrap(), row);
    assert!(s.mark_exec_sent(&row.id).await.unwrap(), "it goes out again when its worker comes back");
    s.create_exec(named("b-1.1.2.0")).await.unwrap();
    let (kept, new) = s.create_sent_exec(named("b-1.1.2.0"), None).await.unwrap();
    assert!(!new && kept.state == ExecState::Queued, "one that was there stays as it is");
    s.create_exec(new_exec(&b)).await.unwrap();
    assert_eq!(s.open_exec_counts().await.unwrap(), HashMap::from([(a.clone(), 2), (b.clone(), 1)]));
    let asker = new_exec(&a).requested_by;
    assert_eq!(s.askers_of_open_execs().await.unwrap(), HashSet::from([asker]));
    assert!(s.finish_exec("b-1.1.1.0", &ToolOutput::ok("hi"), 1).await.unwrap());
    assert_eq!(s.open_exec_counts().await.unwrap()[&a], 1);
}

#[tokio::test]
async fn a_sessions_calls_are_its_own_and_in_order() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let calls = [("b-1.2.4.0", "look"), ("b-1.2.3.0", "write"), ("b-1.2.5.0", "shell"), ("b-1.21.1.0", "look")];
    for (id, tool) in calls {
        let new = NewExec { id: Some(id.into()), tool: tool.into(), ..new_exec(&w) };
        s.create_exec(new).await.unwrap();
    }
    let looked = ToolOutput::ok("seen").with_metadata(json!({"looked": true}));
    s.finish_exec("b-1.2.4.0", &looked, 1).await.unwrap();
    s.finish_exec("b-1.2.3.0", &ToolOutput::error("no"), 1).await.unwrap();
    s.finish_exec("b-1.2.5.0", &ToolOutput::ok("hi"), 1).await.unwrap();
    let calls = s.session_calls("b-1", 2, &["look", "write"]).await.unwrap();
    let brief: Vec<_> = calls.iter().map(|c| (c.tool.as_str(), c.ok)).collect();
    assert_eq!(brief, [("look", true), ("write", false)], "the shell and session 21 are not asked for");
    assert_eq!(calls[0].metadata["looked"], true);
    assert!(s.session_calls("b-1", 21, &["look"]).await.unwrap().is_empty(), "it is not finished");
}

#[tokio::test]
async fn the_last_look_of_a_task_is_the_last_that_showed_its_pages() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let seen = || ToolOutput::ok("seen").with_metadata(json!({"looked": true}));
    for (id, cwd, port, out) in [
        ("b-1.1.1.0", "agents/b-1/T-7", 1, Some(seen())),
        ("b-1.1.2.0", "agents/b-1/T-7", 2, Some(seen())),
        ("b-1.1.3.0", "agents/b-1/T-7", 3, Some(ToolOutput::ok("no page came"))),
        ("b-1.1.4.0", "agents/b-1/T-7", 4, Some(ToolOutput::error("the build failed"))),
        ("b-1.1.5.0", "agents/b-1/T-7", 5, None),
        ("b-2.1.1.0", "agents/b-2/T-77", 6, Some(seen())),
        ("gate.1.0", "gate-audit/shop/1.0", 7, Some(seen())),
    ] {
        let (input, cwd) = (json!({"port": port}), Some(cwd.into()));
        let new = NewExec { id: Some(id.into()), tool: "look".into(), input, cwd, ..new_exec(&w) };
        s.create_exec(new).await.unwrap();
        if let Some(out) = out {
            s.finish_exec(id, &out, 1).await.unwrap();
        }
    }
    assert_eq!(s.last_look_of("T-7", 0).await.unwrap(), Some(json!({"port": 2})));
    assert_eq!(s.last_look_of("T-77", 0).await.unwrap(), Some(json!({"port": 6})));
    assert_eq!(s.last_look_of("T-8", 0).await.unwrap(), None);
    assert_eq!(s.last_look_of("T-7", now_ms() + 1000).await.unwrap(), None, "too old to go by");

    let run = s.current_run("demo").await.unwrap().id;
    assert!(s.looks_that_showed(run, 0, 9).await.unwrap().is_empty(), "nobody of this run looked");
    let agent = new_exec(&w).requested_by;
    let new = crate::NewAgent { id: agent, run_id: run, cluster: "c".into(), role: "builder".into() };
    s.upsert_agent(new).await.unwrap();
    let ports =
        |looks: Vec<ShownLook>| -> Vec<i64> { looks.iter().map(|look| look.input["port"].as_i64().unwrap()).collect() };
    assert_eq!(ports(s.looks_that_showed(run, 0, 9).await.unwrap()), [7, 6, 2, 1]);
    assert_eq!(ports(s.looks_that_showed(run, 0, 2).await.unwrap()), [7, 6]);
    assert!(s.looks_that_showed(run, now_ms() + 1000, 9).await.unwrap().is_empty());

    let new = NewExec { id: Some("b-3.1.1.0".into()), tool: "look".into(), input: json!({"port": 8}), ..new_exec(&w) };
    s.create_exec(new).await.unwrap();
    let found = json!([{"page": "/b", "kind": "sign_in"}, {"page": "/a", "kind": "overflow"}]);
    let out = seen().with_metadata(json!({"looked": true, "pages": ["/a", "/b"], "opened": ["/b"], "found": found}));
    s.finish_exec("b-3.1.1.0", &out, 1).await.unwrap();
    let looks = s.looks_that_showed(run, 0, 2).await.unwrap();
    assert_eq!(looks[0].opened, Some(vec!["/b".to_owned()]));
    assert_eq!(looks[1].opened, None, "that one did not say");
    assert_eq!((&looks[0].turned_away[..], looks[1].turned_away.len()), (&["/b".to_owned()][..], 0));
}

#[tokio::test]
async fn the_newest_looks_are_those_of_the_run_with_pictures() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let run = s.current_run("demo").await.unwrap().id;
    let agent = new_exec(&w).requested_by;
    let new = crate::NewAgent { id: agent.clone(), run_id: run, cluster: "c".into(), role: "builder".into() };
    s.upsert_agent(new).await.unwrap();
    for (id, tool, by, label) in [
        ("b.1.1.0", "look", agent.as_str(), Some("/a")),
        ("b.1.2.0", "look", agent.as_str(), None),
        ("b.1.3.0", "browse", agent.as_str(), Some("/x")),
        ("b.1.4.0", "look", "another-run", Some("/y")),
        ("b.1.5.0", "look", agent.as_str(), Some("/b")),
        ("b.1.6.0", "bash", agent.as_str(), None),
    ] {
        let cwd = Some("agents/b/T-7".to_owned());
        let new = NewExec { id: Some(id.into()), tool: tool.into(), requested_by: by.into(), cwd, ..new_exec(&w) };
        s.create_exec(new).await.unwrap();
        let picture = |l: &str| Picture { label: l.into(), file: Some("f.jpg".into()), ..Picture::default() };
        let out = ToolOutput { images: label.map(picture).into_iter().collect(), ..ToolOutput::ok("seen") };
        s.finish_exec(id, &out, 1).await.unwrap();
    }
    let of = |rows: Vec<LookRow>| rows.iter().map(|r| r.pictures[0].label.clone()).collect::<Vec<_>>();
    let newest = s.newest_looks(run, 99, 9).await.unwrap();
    assert_eq!((newest[0].agent.as_str(), newest[0].cwd.as_deref()), (agent.as_str(), Some("agents/b/T-7")));
    assert_eq!(of(newest), ["/b", "/a"]);
    assert_eq!(of(s.newest_looks(run, 99, 1).await.unwrap()), ["/b"]);
    assert_eq!(of(s.newest_looks(run, 2, 9).await.unwrap()), ["/b"], "the older calls are not searched");
    assert!(s.newest_looks(run + 1, 99, 9).await.unwrap().is_empty());
    // Another project is busy meanwhile: its calls take nothing from what this one is searched for.
    let other = s.current_run("other").await.unwrap().id;
    for n in 0..9 {
        let new = NewExec { id: Some(format!("c.1.{n}.0")), requested_by: "c".into(), ..new_exec(&w) };
        s.for_run(other).create_exec(new).await.unwrap();
        s.finish_exec(&format!("c.1.{n}.0"), &ToolOutput::ok("seen"), 1).await.unwrap();
    }
    assert_eq!(of(s.newest_looks(run, 2, 9).await.unwrap()), ["/b"]);
}

#[tokio::test]
async fn the_files_read_are_those_of_one_caller() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    for (id, tool, path, fine) in [
        ("critic.1.a.1.0", "read", "src/b.rs", true),
        ("critic.1.a.2.0", "read", "src/b.rs", true),
        ("critic.1.a.2.1", "read", "src/a.rs", true),
        ("critic.1.a.3.0", "read", "src/gone.rs", false),
        ("critic.1.a.4.0", "list", "src", true),
        ("critic.1.ab.1.0", "read", "src/other.rs", true),
    ] {
        let new = NewExec { id: Some(id.into()), tool: tool.into(), input: json!({"path": path}), ..new_exec(&w) };
        s.create_exec(new).await.unwrap();
        let out = if fine { ToolOutput::ok("x") } else { ToolOutput::error("there is no such file") };
        s.finish_exec(id, &out, 1).await.unwrap();
    }
    assert_eq!(s.files_read("critic.1.a").await.unwrap(), ["src/a.rs", "src/b.rs"]);
}

#[tokio::test]
async fn the_looks_in_a_folder_are_those_of_one_caller_and_of_no_other_run() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    for (id, by, cwd) in [
        ("g.1", "gate", "gate-main/demo/7.0.a"),
        ("g.2", "gate", "gate-main/demo/71.0.a"),
        ("g.3", "gate", "gate/demo/7.0.a"),
        ("g.4", "builder-01", "gate-main/demo/7.0.a"),
        ("g.5", "gate", "gate-main/demo/7.2.b"),
    ] {
        let (tool, by) = ("look".to_owned(), by.to_owned());
        let new = NewExec { id: Some(id.into()), tool, requested_by: by, cwd: Some(cwd.into()), ..new_exec(&w) };
        s.create_exec(new).await.unwrap();
        let picture = Picture { label: id.into(), file: Some("f.jpg".into()), ..Picture::default() };
        let out = ToolOutput { images: vec![picture], ..ToolOutput::ok("seen") };
        s.finish_exec(id, &out, 1).await.unwrap();
    }
    let seen = async |since, limit| {
        let rows = s.looks_in(("gate", "gate-main/demo/7."), since, 99, limit).await.unwrap();
        rows.iter().map(|r| r.pictures[0].label.clone()).collect::<Vec<_>>()
    };
    assert_eq!(seen(0, 9).await, ["g.5", "g.1"]);
    assert_eq!(seen(0, 1).await, ["g.5"]);
    assert!(seen(now_ms() + 1000, 9).await.is_empty());
}

#[tokio::test]
async fn an_exec_finishes_once() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let (x, _) = s.create_exec(new_exec(&w)).await.unwrap();
    assert!(x.is_open());
    assert_eq!(s.open_execs(&w).await.unwrap().len(), 1);
    s.mark_exec_sent(&x.id).await.unwrap();
    assert_eq!(s.exec(&x.id).await.unwrap().unwrap().state, ExecState::Sent);
    assert!(s.finish_exec(&x.id, &ToolOutput::ok("Linux"), 12).await.unwrap());
    assert!(!s.finish_exec(&x.id, &ToolOutput::error("again"), 99).await.unwrap());
    s.mark_exec_sent(&x.id).await.unwrap();
    let got = s.exec(&x.id).await.unwrap().unwrap();
    assert_eq!((got.state, got.duration_ms), (ExecState::Done, Some(12)));
    assert_eq!(got.output, Some(ToolOutput::ok("Linux")));
    assert!(s.open_execs(&w).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_error_output_fails_the_exec() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let (x, _) = s.create_exec(new_exec(&w)).await.unwrap();
    s.finish_exec(&x.id, &ToolOutput::error("no such file"), 1).await.unwrap();
    assert_eq!(s.exec(&x.id).await.unwrap().unwrap().state, ExecState::Failed);
}

#[tokio::test]
async fn a_named_exec_is_created_once_and_found_again() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let named = NewExec { id: Some("builder-01.3.12.0".into()), ..new_exec(&w) };
    let (x, created) = s.create_exec(named.clone()).await.unwrap();
    assert!(created);
    assert_eq!(x.id, "builder-01.3.12.0");
    s.finish_exec(&x.id, &ToolOutput::ok("done"), 5).await.unwrap();
    let same = NewExec { input: json!({"command": "uname"}), ..named.clone() };
    let (y, created) = s.create_exec(same).await.unwrap();
    assert!(!created, "the same id with the same call finds the first exec");
    assert_eq!((y.state, y.input), (ExecState::Done, json!({"command": "uname"})));
    let changed = NewExec { input: json!({"command": "other"}), ..named.clone() };
    assert!(
        matches!(s.create_exec(changed).await, Err(StoreError::Refused(_))),
        "the same id with another payload is refused, never answered with the old row"
    );
    let other_worker = NewExec { worker_id: enrolled(&s, "b").await, ..named.clone() };
    assert!(
        matches!(s.create_exec(other_worker).await, Err(StoreError::Refused(_))),
        "the same id sent to another worker is refused"
    );
    let other_cwd = NewExec { cwd: Some("elsewhere".into()), ..named };
    assert!(
        matches!(s.create_exec(other_cwd).await, Err(StoreError::Refused(_))),
        "the same id with another cwd is refused"
    );
}

fn sandbox(network: &str) -> Sandbox {
    serde_json::from_value(json!({
        "name": "builder-01",
        "dir": "agents/builder-01",
        "image": "andaime-sandbox:0.1.0",
        "cpus": 2.0,
        "memory_mb": 4096,
        "pids": 512,
        "network": network,
    }))
    .unwrap()
}

#[tokio::test]
async fn an_exec_keeps_its_sandbox_and_an_open_one_takes_the_latest() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let named = NewExec { id: Some("builder-01.1.1.0".into()), ..new_exec(&w) };
    let (x, created) = s.create_exec_in(named.clone(), Some(sandbox("none"))).await.unwrap();
    assert!(created);
    assert_eq!(x.sandbox, Some(sandbox("none")));
    assert_eq!(s.open_execs(&w).await.unwrap()[0].sandbox, Some(sandbox("none")), "it goes out again with it");
    // Asked again while open: the latest sandbox goes out with it.
    let (y, created) = s.create_exec_in(named.clone(), Some(sandbox("default"))).await.unwrap();
    assert!(!created);
    assert_eq!(s.exec(&y.id).await.unwrap().unwrap().sandbox, Some(sandbox("default")));
    // Once it ended, it stays as it ran.
    s.finish_exec(&y.id, &ToolOutput::ok("done"), 1).await.unwrap();
    let (z, _) = s.create_exec_in(named, None).await.unwrap();
    assert_eq!(z.sandbox, Some(sandbox("default")));
    // The worker's own calls have none, and their rows say nothing about it.
    let (plain, _) = s.create_exec(new_exec(&w)).await.unwrap();
    assert_eq!(s.exec(&plain.id).await.unwrap().unwrap().sandbox, None);
    assert!(serde_json::to_value(&plain).unwrap().get("sandbox").is_none());
}

#[tokio::test]
async fn exec_ids_are_checked() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    for bad in ["", "a/b", "../x", "a b", &"x".repeat(129)] {
        assert!(!valid_exec_id(bad), "{bad:?}");
        assert!(s.create_exec(NewExec { id: Some(bad.to_owned()), ..new_exec(&w) }).await.is_err());
    }
    assert!(valid_exec_id("x_01jabc"));
}

#[tokio::test]
async fn refused_execs_requeue_and_stale_ones_expire() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let (x, _) = s.create_exec(new_exec(&w)).await.unwrap();
    s.mark_exec_sent(&x.id).await.unwrap();
    assert!(!s.requeue_exec(&x.id, "w-99").await.unwrap(), "only by the worker it went to");
    assert!(s.requeue_exec(&x.id, &w).await.unwrap());
    let row = s.exec(&x.id).await.unwrap().unwrap();
    assert_eq!((row.state, row.sent_at), (ExecState::Queued, None));

    // Nothing is stale yet.
    assert!(s.expire_execs(std::slice::from_ref(&w), 60_000, 3_600_000).await.unwrap().is_empty());
    // Connected and sent long ago (a negative grace puts the deadline in the past), unless
    // the worker said it starts later.
    s.mark_exec_sent(&x.id).await.unwrap();
    assert!(!s.delay_exec(&x.id, "w-99", 600_000).await.unwrap(), "only by the worker it went to");
    assert!(s.delay_exec(&x.id, &w, 600_000).await.unwrap());
    assert!(s.expire_execs(std::slice::from_ref(&w), -2 * 61_000 - 60_000, 3_600_000).await.unwrap().is_empty());
    s.mark_exec_sent(&x.id).await.unwrap();
    let gone = s.expire_execs(std::slice::from_ref(&w), -2 * 61_000 - 60_000, 3_600_000).await.unwrap();
    assert_eq!(gone, [(x.id.clone(), w.clone())]);
    let row = s.exec(&x.id).await.unwrap().unwrap();
    assert!(row.state == ExecState::Failed && row.output.unwrap().content.contains("did not answer"));
    // Sent to a worker that is away: it waits for the worker's journal, however old.
    let (v, _) = s.create_exec(new_exec(&w)).await.unwrap();
    s.mark_exec_sent(&v.id).await.unwrap();
    assert!(s.expire_execs(&[], 60_000, -1).await.unwrap().iter().all(|(id, _)| id != &v.id));
    // Not connected: created long ago.
    let (y, _) = s.create_exec(new_exec(&w)).await.unwrap();
    assert!(s.expire_execs(&[], 60_000, 3_600_000).await.unwrap().is_empty());
    let gone = s.expire_execs(&[], 60_000, -1).await.unwrap();
    assert!(gone.contains(&(y.id.clone(), w.clone())), "{gone:?}");
    assert!(s.exec(&y.id).await.unwrap().unwrap().output.unwrap().content.contains("offline"));
    // Revoked: every open exec fails at once, the sent one that waited too.
    let (z, _) = s.create_exec(new_exec(&w)).await.unwrap();
    let mut failed = s.fail_open_execs(&w, "revoked").await.unwrap();
    failed.sort();
    let mut want = vec![v.id, z.id];
    want.sort();
    assert_eq!(failed, want);
}

#[tokio::test]
async fn an_exec_given_up_says_whether_it_can_have_run_and_is_never_sent() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let (queued, _) = s.create_exec(new_exec(&w)).await.unwrap();
    assert_eq!(s.abandon_exec(&queued.id).await.unwrap(), Some(Abandoned::NotSent));
    assert!(!s.mark_exec_sent(&queued.id).await.unwrap(), "a given-up exec never goes out");
    let row = s.exec(&queued.id).await.unwrap().unwrap();
    assert!(row.state == ExecState::Failed && row.output.unwrap().content.contains("did not run"));
    assert!(s.open_execs(&w).await.unwrap().is_empty(), "nothing to re-send on reconnect");

    let (sent, _) = s.create_exec(new_exec(&w)).await.unwrap();
    assert!(s.mark_exec_sent(&sent.id).await.unwrap());
    assert_eq!(s.abandon_exec(&sent.id).await.unwrap(), Some(Abandoned::Sent { worker_id: w.clone() }));
    let row = s.exec(&sent.id).await.unwrap().unwrap();
    assert!(row.output.unwrap().content.contains("may have run"));
    assert!(!s.finish_exec(&sent.id, &ToolOutput::ok("late"), 1).await.unwrap(), "a late result changes nothing");

    let (done, _) = s.create_exec(new_exec(&w)).await.unwrap();
    s.finish_exec(&done.id, &ToolOutput::ok("Linux"), 1).await.unwrap();
    let Some(Abandoned::Done(row)) = s.abandon_exec(&done.id).await.unwrap() else { panic!("not done") };
    assert_eq!(row.output, Some(ToolOutput::ok("Linux")));
    assert_eq!(s.abandon_exec("x_none").await.unwrap(), None);
}

#[tokio::test]
async fn an_exec_needs_a_real_unrevoked_worker() {
    let (_d, s) = store().await;
    assert!(matches!(s.create_exec(new_exec("w-99")).await, Err(StoreError::NoSuchWorker(_))));
    assert!(matches!(s.create_sent_exec(new_exec("w-99"), None).await, Err(StoreError::NoSuchWorker(_))));
    let w = enrolled(&s, "a").await;
    assert!(s.revoke_worker(&w).await.unwrap());
    assert!(matches!(s.create_exec(new_exec(&w)).await, Err(StoreError::WorkerRevoked(_))));
    assert!(
        matches!(s.create_sent_exec(new_exec(&w), None).await, Err(StoreError::WorkerRevoked(_))),
        "a call that would go out at once is refused too"
    );
    assert!(s.open_execs(&w).await.unwrap().is_empty());
}

#[tokio::test]
async fn revoking_a_worker_fails_its_open_execs_in_one_write() {
    let (_d, s) = store().await;
    let (a, b) = (enrolled(&s, "a").await, enrolled(&s, "b").await);
    let (queued, _) = s.create_exec(new_exec(&a)).await.unwrap();
    let (sent, _) = s.create_sent_exec(new_exec(&a), None).await.unwrap();
    let (other, _) = s.create_exec(new_exec(&b)).await.unwrap();
    let failed = s.revoke_worker_and_fail_execs(&a, "revoked by test").await.unwrap().expect("the worker exists");
    let mut sorted = failed;
    sorted.sort();
    let mut want = vec![queued.id.clone(), sent.id.clone()];
    want.sort();
    assert_eq!(sorted, want);
    assert!(s.worker(&a).await.unwrap().unwrap().revoked);
    for id in [queued.id, sent.id] {
        let row = s.exec(&id).await.unwrap().unwrap();
        assert_eq!(row.state, ExecState::Failed);
        assert!(row.output.unwrap().content.contains("revoked by test"));
    }
    assert!(s.exec(&other.id).await.unwrap().unwrap().is_open(), "another worker's call stays open");
    assert!(s.revoke_worker_and_fail_execs("w-99", "x").await.unwrap().is_none());
    // The plain revoke does the same for its own worker.
    assert!(s.revoke_worker(&b).await.unwrap());
    assert_eq!(s.exec(&other.id).await.unwrap().unwrap().state, ExecState::Failed);
    assert!(s.open_execs(&b).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_exec_racing_a_revoke_never_stays_open() {
    let (_d, s) = store().await;
    for i in 0..8 {
        let w = enrolled(&s, &format!("w{i}")).await;
        let new = NewExec { id: None, worker_id: w.clone(), ..new_exec(&w) };
        let (s1, s2) = (s.clone(), s.clone());
        let create = tokio::spawn(async move { s1.create_sent_exec(new, None).await });
        let w2 = w.clone();
        let revoke = tokio::spawn(async move { s2.revoke_worker_and_fail_execs(&w2, REVOKED_EXEC_REASON).await });
        let created = if i % 2 == 0 {
            let created = create.await.unwrap();
            revoke.await.unwrap().unwrap().unwrap();
            created
        } else {
            revoke.await.unwrap().unwrap().unwrap();
            create.await.unwrap()
        };
        match created {
            Ok((row, true)) => {
                let row = s.exec(&row.id).await.unwrap().unwrap();
                assert!(!row.is_open(), "an exec created before the revoke is failed by it");
            }
            Err(StoreError::WorkerRevoked(id)) => assert_eq!(id, w),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(s.open_execs(&w).await.unwrap().is_empty(), "iteration {i}");
    }
}

#[tokio::test]
async fn open_and_recent_execs_are_ordered() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(s.create_exec(new_exec(&w)).await.unwrap().0.id);
    }
    let open: Vec<_> = s.open_execs(&w).await.unwrap().into_iter().map(|x| x.id).collect();
    assert_eq!(open, ids);
    let recent: Vec<_> = s.recent_execs(2).await.unwrap().into_iter().map(|x| x.id).collect();
    assert_eq!(recent, [ids[2].clone(), ids[1].clone()]);
    assert_eq!(s.exec_count(0).await.unwrap(), 3);
    assert_eq!(s.exec_count(now_ms() + 1000).await.unwrap(), 0);
}
