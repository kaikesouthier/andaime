use super::*;
use crate::hub::HubError;
use crate::hub::testing::enroll_as;
use crate::run::RunSettings;
use crate::run::prove::write::TRY_TEST;
use crate::run::testkit::Kit;
use andaime_agent::Role;
use andaime_proto::Capabilities;
use futures::stream::BoxStream;
use serde_json::json;
use std::sync::Mutex;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct TestLink {
    execs: Mutex<Vec<NewExec>>,
    caps: Option<Capabilities>,
}

impl TestLink {
    fn new(caps: Option<Capabilities>) -> Arc<Self> {
        Arc::new(Self { execs: Mutex::new(Vec::new()), caps })
    }

    fn execs(&self) -> Vec<NewExec> {
        self.execs.lock().unwrap().clone()
    }
}

#[async_trait]
impl WorkerLink for TestLink {
    fn online(&self) -> Vec<String> {
        vec!["w-1".into()]
    }

    fn worker_caps(&self, _worker: &str) -> Option<Capabilities> {
        self.caps.clone()
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<andaime_proto::Sandbox>,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.execs.lock().unwrap().push(exec);
        Ok(ToolOutput::ok("done"))
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

fn builder_caller() -> Caller {
    Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) }
}

async fn call(host: &AgentHost, id: &str, name: &str, args: &Value) -> HostResult {
    let cancel = CancellationToken::new();
    host.call(HostCall { exec_id: id.into(), name, args, cancel: &cancel }).await
}

#[test]
fn browse_is_offered_to_researchers_and_the_web_tools_get_their_time() {
    assert!(offered(Role::Researcher, "browse", false) && !offered(Role::Builder, "browse", false));
    assert!(offered(Role::Builder, "look", false) && offered(Role::Auditor, "look", false));
    assert!(!offered(Role::Researcher, "look", false) && !READ_ONLY_TOOLS.contains(&"look"));
    assert!(offered(Role::Builder, "release_lease", false) && !offered(Role::Researcher, "release_lease", false));
    for tool in ["web_fetch", "web_search", "shell", "note", "apply_patch", "test", "env", "note_search", "todo"] {
        assert!(offered(Role::Builder, tool, false) && offered(Role::Researcher, tool, false), "{tool}");
        assert!(offered(Role::Builder, tool, true) && offered(Role::Researcher, tool, true), "{tool}");
    }
    assert!(!offered(Role::Builder, "spawn_helper", false) && !offered(Role::Researcher, "spawn_helper", false));
    assert!(offered(Role::Builder, "spawn_helper", true) && offered(Role::Researcher, "spawn_helper", true));
    for role in [Role::Planner, Role::Auditor, Role::Overseer, Role::Desk] {
        assert!(!offered(role, "spawn_helper", true), "{role:?}");
    }
    assert!(["web_fetch", "browse", "look"].iter().all(|tool| WORKER_TOOLS.contains(tool)));
    for tool in ["apply_patch", "test", "env"] {
        assert!(WORKER_TOOLS.contains(&tool), "{tool}");
    }
    assert!(!READ_ONLY_TOOLS.contains(&"web_fetch"), "a web call holds the agent's sandbox alone");
    assert!(READ_ONLY_TOOLS.contains(&"env"), "the planner can inspect the worker's toolchain");
    assert!(!READ_ONLY_TOOLS.contains(&"apply_patch") && !READ_ONLY_TOOLS.contains(&"test"));
    assert_eq!(exec_timeout("web_fetch", &json!({})), WEB_FETCH_TIMEOUT_SECS);
    assert_eq!(exec_timeout("browse", &json!({})), BROWSE_TIMEOUT_SECS);
    assert_eq!(exec_timeout("look", &json!({})), LOOK_TIMEOUT_SECS);
}

#[test]
fn shell_calls_get_their_own_timeout_and_a_margin() {
    assert_eq!(exec_timeout("read", &json!({})), DEFAULT_TIMEOUT_SECS);
    assert_eq!(exec_timeout("shell", &json!({"command": "x"})), DEFAULT_TIMEOUT_SECS + SHELL_MARGIN_SECS);
    assert_eq!(exec_timeout("shell", &json!({"command": "x", "timeout_secs": 600})), 630);
    assert_eq!(exec_timeout("shell", &json!({"command": "x", "timeout_secs": u64::MAX})), MAX_TIMEOUT_SECS);
    assert_eq!(exec_timeout("test", &json!({})), TEST_TIMEOUT_SECS + SHELL_MARGIN_SECS);
    assert_eq!(exec_timeout("test", &json!({"timeout_secs": 600})), 630);
    assert_eq!(exec_timeout("apply_patch", &json!({})), DEFAULT_TIMEOUT_SECS);
}

#[test]
fn worker_tool_manifests_describe_the_surface_and_follow_worker_capabilities() {
    let all = worker_tool_manifest();
    let names: Vec<&str> = all.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, WORKER_TOOLS);
    assert!(!names.contains(&"repo"), "the worker's own tool is not offered to models");
    let patch = all.iter().find(|m| m.name == "apply_patch").unwrap();
    assert!(patch.mutates_files && !patch.read_only && patch.requires.iter().any(|r| r == "fs"));
    assert_eq!(patch.parameters["type"], "object");
    let caps = Capabilities { tools: vec!["env".into(), "read".into(), "shell".into()], ..Capabilities::default() };
    let filtered_manifests = worker_tools_for(Some(&caps));
    let filtered: Vec<&str> = filtered_manifests.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(filtered, ["read", "shell", "env"], "registry order, filtered by caps");
    assert!(worker_supports(Some(&caps), "env") && !worker_supports(Some(&caps), "apply_patch"));
    assert!(worker_supports(None, "apply_patch"), "an older worker with no list keeps the compiled tools");
    let empty = Capabilities::default();
    assert_eq!(worker_tools_for(Some(&empty)).len(), WORKER_TOOLS.len());
    assert!(worker_supports(Some(&empty), "apply_patch"));
}

/// What a builder is told about its tools goes out with every one of its turns, and a provider
/// that keeps only the end of a long prompt has room for 85,000 characters in all. So a tool
/// says what it is for and what is easily done wrong; the rest belongs into its errors, its
/// results or its `help`.
#[test]
fn a_builders_tools_are_told_in_few_words() {
    const BUDGET: usize = 11_000;
    let web_search = crate::run::search::WebSearchTool::from_config(
        &crate::config::Config::default(),
        &crate::config::Env::new(HashMap::new()),
    );
    let worker = worker_tool_manifest().into_iter().map(|m| (m.name, m.description, m.parameters));
    let ours = crate::run::tools::agent_tools(TestLink::new(None)).into_iter().map(|t| t.spec());
    let ours = ours.chain([web_search.unwrap().spec()]).map(|s| (s.name, s.description, s.parameters));
    // `try_test` goes to those who write tests, who do not get `prove`, which is longer.
    let mut sizes: Vec<(usize, String)> = worker
        .chain(ours)
        .filter(|(name, ..)| offered(Role::Builder, name, true) && name != TRY_TEST)
        .map(|(name, about, takes)| {
            let chars = [&name, &about, &takes.to_string()].iter().map(|text| text.chars().count()).sum();
            (chars, name)
        })
        .collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    let total: usize = sizes.iter().map(|(chars, _)| chars).sum();
    let told = sizes.iter().map(|(chars, name)| format!("{name} {chars}")).collect::<Vec<_>>().join(", ");
    println!("{total}: {told}");
    assert!(sizes.len() > 20, "{told}");
    assert!(total < BUDGET, "a builder's tools take {total} characters of its {BUDGET}, the biggest first: {told}");
}

/// The end stays, for the watch reads there how a command ended.
#[test]
fn a_long_result_reaches_the_agent_short_with_its_end_and_the_way_to_the_rest() {
    let log = format!("start\n{}[exit code: 3]", "a line of a long log\n".repeat(2800));
    let long = ToolOutput::ok(log.clone()).with_metadata(json!({"output_bytes": 5_000_000}));
    for tool in ["shell", "test"] {
        let got = for_agent(tool, long.clone()).content;
        assert!(got.len() <= USUAL_BYTES && got.len() > 9_000, "{}", got.len());
        assert!(got.starts_with("start\n") && got.ends_with("\n[exit code: 3]"));
        assert!(got.contains("[... 49") && got.contains("/tmp/out.txt"), "{got}");
    }
    assert!(for_agent("web_fetch", long).content.len() <= ASKED_BYTES, "an older worker's whole page");
    let short = for_agent("read", ToolOutput::error("x".repeat(20_000)));
    assert!(short.is_error && short.content.len() == 20_000, "what was asked for is not cut again");
}

/// Seen live: seven hand-ins in ten hours were refused with "an exec id cannot name another worker", each after its
/// agent had moved. It handed in again, a round later.
#[tokio::test]
async fn what_a_moved_agent_hands_in_begins_anew_on_its_new_worker() {
    struct HandIn(Mutex<Vec<String>>);

    #[async_trait]
    impl ControllerTool for HandIn {
        fn spec(&self) -> andaime_core::ToolSpec {
            andaime_core::ToolSpec { name: "finish".into(), description: String::new(), parameters: json!({}) }
        }

        async fn call(&self, _: &RunCtx, _: &Caller, exec_id: &str, _: &Value) -> HostResult {
            self.0.lock().unwrap().push(exec_id.to_owned());
            HostResult::ok("handed in")
        }
    }

    let kit = Kit::new().await;
    let (old, new) = (enroll_as(&kit.ctx.store, "w-1").await, enroll_as(&kit.ctx.store, "w-2").await);
    let tool = Arc::new(HandIn(Mutex::default()));
    for (id, worker) in [("e.1.commit", &old), ("e.2.commit", &new)] {
        let exec = NewExec {
            id: Some(id.into()),
            worker_id: worker.clone(),
            tool: "repo".into(),
            input: json!({"action": "commit"}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "builder-01".into(),
        };
        kit.ctx.store.create_exec(exec).await.unwrap();
    }
    let host = AgentHost::new(
        kit.ctx.clone(),
        TestLink::new(None),
        Place::new(new.clone(), "builder-01", "T-001"),
        PathRules::new(Some("/work/T-001".to_owned()), &[]).unwrap(),
        builder_caller(),
        &[Arc::clone(&tool) as Arc<dyn ControllerTool>],
    );
    for id in ["e.0", "e.1", "e.2"] {
        assert_eq!(call(&host, id, "finish", &json!({})).await.content, "handed in");
    }
    let begun_there = format!("e.1.{new}");
    assert_eq!(*tool.0.lock().unwrap(), ["e.0", begun_there.as_str(), "e.2"], "here a restart goes on where it was");
}

/// Seen live: an agent moved to another worker in the middle of four reads was told that an
/// exec id cannot name another worker, four times, and a watchdog took it for a loop.
#[tokio::test]
async fn a_moved_agent_gets_its_open_calls_answered() {
    struct Moved(andaime_store::Store, Mutex<Vec<String>>);

    #[async_trait]
    impl WorkerLink for Moved {
        fn online(&self) -> Vec<String> {
            vec!["w-2".into()]
        }

        async fn run(
            &self,
            exec: NewExec,
            _sandbox: Option<andaime_proto::Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            self.0.create_exec(exec.clone()).await.map_err(|e| LinkError::Refused(HubError::Store(e)))?;
            self.1.lock().unwrap().push(exec.id.unwrap());
            Ok(ToolOutput::ok("ran on w-2"))
        }

        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    let kit = Kit::new().await;
    let (old, new) = (enroll_as(&kit.ctx.store, "w-1").await, enroll_as(&kit.ctx.store, "w-2").await);
    let link = Arc::new(Moved(kit.ctx.store.clone(), Mutex::default()));
    let host = AgentHost::new(
        kit.ctx.clone(),
        Arc::clone(&link) as Arc<dyn WorkerLink>,
        Place::new(new.clone(), "builder-01", "T-001"),
        PathRules::new(Some("/work/T-001".to_owned()), &[]).unwrap(),
        builder_caller(),
        &[],
    );
    let path = json!({"path": "a.txt"});
    let write = json!({"path": "a.txt", "content": "x"});
    let asked = async |id: &str, tool: &str, input: &Value, answer: ToolOutput| {
        let exec = NewExec {
            id: Some(id.into()),
            worker_id: old.clone(),
            tool: tool.into(),
            input: input.clone(),
            cwd: Some("agents/builder-01/T-001".into()),
            timeout_secs: 60,
            requested_by: "builder-01".into(),
        };
        kit.ctx.store.create_exec(exec).await.unwrap();
        kit.ctx.store.finish_exec(id, &answer, 1).await.unwrap();
    };
    let left = || ToolOutput::error(format!("Error: {}", evacuated_from(&old)));
    asked("e.0", "read", &path, ToolOutput::ok("read on w-1")).await;
    asked("e.1", "read", &path, left()).await;
    asked("e.2", "write", &write, left()).await;
    asked("e.3", "write", &write, ToolOutput::error(format!("Error: {}", gone_with(&old)))).await;

    assert_eq!(call(&host, "e.0", "read", &path).await.content, "read on w-1", "it had its answer there");
    assert_eq!(call(&host, "e.1", "read", &path).await.content, "ran on w-2", "a read is asked again");
    let cut = call(&host, "e.2", "write", &write).await;
    assert!(cut.is_error && cut.content.contains("moved to another worker"), "{}", cut.content);
    let lost = call(&host, "e.3", "write", &write).await;
    assert!(lost.is_error && lost.content.contains("is gone"), "{}", lost.content);
    assert!(!lost.content.contains("came along"), "nothing did: {}", lost.content);
    assert_eq!(*link.1.lock().unwrap(), [format!("e.1.{new}")], "a write never runs twice unseen");
    // An id used for something else is still refused.
    let other = call(&host, "e.0", "read", &json!({"path": "b.txt"})).await;
    assert!(other.is_error && other.content.contains("was refused"), "{}", other.content);
}

/// Each agent used to find out for itself how the project is served, a build at a time.
#[tokio::test]
async fn a_look_that_shows_nothing_says_how_the_pages_were_shown_to_others() {
    struct Dark;

    #[async_trait]
    impl WorkerLink for Dark {
        fn online(&self) -> Vec<String> {
            vec!["w-1".into()]
        }

        async fn run(
            &self,
            _exec: NewExec,
            _sandbox: Option<andaime_proto::Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            Ok(ToolOutput::error("Nothing answered on port 3000."))
        }

        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    let kit = Kit::new().await;
    let worker = enroll_as(&kit.ctx.store, "w-1").await;
    let host = AgentHost::new(
        kit.ctx.clone(),
        Arc::new(Dark),
        Place::new(worker.clone(), "builder-01", "T-001"),
        PathRules::new(Some("/work/T-001".to_owned()), &[]).unwrap(),
        builder_caller(),
        &[],
    );
    let tried = json!({"start": "node server.js", "port": 3000, "pages": ["/plans"]});
    assert_eq!(call(&host, "e.0", "look", &tried).await.content, "Nothing answered on port 3000.");

    let new = andaime_store::NewAgent {
        id: "builder-02".into(),
        run_id: kit.ctx.run_id,
        cluster: "build".into(),
        role: "builder".into(),
    };
    kit.ctx.store.upsert_agent(new).await.unwrap();
    let exec = NewExec {
        id: Some("o.1".into()),
        worker_id: worker,
        tool: "look".into(),
        input: json!({"start": "cd /work/T-002/app && npm run dev", "port": 3000, "pages": ["/"], "widths": [375]}),
        cwd: Some("agents/builder-02/T-002".into()),
        timeout_secs: 60,
        requested_by: "builder-02".into(),
    };
    kit.ctx.store.create_exec(exec).await.unwrap();
    let seen = ToolOutput::ok("one view").with_metadata(json!({"looked": true}));
    kit.ctx.store.finish_exec("o.1", &seen, 1).await.unwrap();

    let r = call(&host, "e.1", "look", &tried).await;
    assert!(r.is_error && r.content.starts_with("Nothing answered on port 3000.\n\n"), "{}", r.content);
    assert!(r.content.contains(r#"- `{"port":3000,"start":"cd app && npm run dev"}` showed `/`"#), "{}", r.content);
    let r = call(&host, "e.2", "read", &json!({"path": "a.txt"})).await;
    assert_eq!(r.content, "Nothing answered on port 3000.", "only a look is told");
}

#[tokio::test]
async fn apply_patch_paths_are_checked_against_the_workspace_and_lease() {
    let kit = Kit::new().await;
    let link = TestLink::new(None);
    let ws = "/work/agents/builder-01/T-001";
    let rules = PathRules::new(Some(ws.to_owned()), &["src/**".to_owned()]).unwrap();
    let place = Place::new("w-1", "builder-01", "T-001");
    let host =
        AgentHost::new(kit.ctx.clone(), Arc::clone(&link) as Arc<dyn WorkerLink>, place, rules, builder_caller(), &[]);
    let ok = json!({"changes": [{"op": "write", "path": "src/a.rs", "content": "x"}]});
    let r = call(&host, "e1", "apply_patch", &ok).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(link.execs().len(), 1);
    assert_eq!(link.execs()[0].tool, "apply_patch");

    for (id, args, want) in [
        ("e2", json!({"changes": [{"op": "write", "path": "docs/out.md", "content": "x"}]}), "lease"),
        ("e3", json!({"changes": [{"op": "move", "path": "src/a.rs", "to": "docs/a.rs"}]}), "lease"),
        (
            "e4",
            json!({"diff": "diff --git a/src/a.rs b/docs/a.rs\nrename from src/a.rs\nrename to docs/a.rs\n"}),
            "lease",
        ),
        ("e5", json!({"changes": [{"op": "write", "path": "/home/user/project/src/a.rs", "content": "x"}]}), ws),
        ("e6", json!({"changes": []}), "not valid"),
        ("e7", json!({"changes": [{"op": "write", "path": "src/a.rs"}]}), "not valid"),
    ] {
        let r = call(&host, id, "apply_patch", &args).await;
        assert!(r.is_error, "{id}: {}", r.content);
        assert!(r.content.contains(want), "{id}: missing {want:?} in {}", r.content);
    }
    assert_eq!(link.execs().len(), 1, "only the valid patch reached the worker");

    // A later valid patch still goes through after refusals.
    let r = call(&host, "e8", "apply_patch", &json!({"diff": "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n"}))
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(link.execs().len(), 2);
}

/// Where agents only read, what they ask for beyond reading and the answers reaches no worker.
#[tokio::test]
async fn an_agent_that_only_reads_runs_nothing_and_writes_only_answers() {
    let mut kit = Kit::new().await;
    let gate = crate::run::GateSettings { fills_in: vec!["answers/".into()], ..kit.ctx.settings.gate.clone() };
    kit.ctx.settings = Arc::new(RunSettings { gate, ..(*kit.ctx.settings).clone() });
    let link = TestLink::new(None);
    let host = AgentHost::new(
        kit.ctx.clone(),
        Arc::clone(&link) as Arc<dyn WorkerLink>,
        Place::new("w-1", "builder-01", "T-001"),
        PathRules::new(Some("/work".to_owned()), &[]).unwrap(),
        builder_caller(),
        &[],
    );
    for (tool, args) in [
        ("shell", json!({"command": "python3 samples/a.py"})),
        ("test", json!({"path": "samples"})),
        ("web_fetch", json!({"url": "https://example.com/"})),
        ("env", json!({})),
        ("write", json!({"path": "samples/a.py", "content": "x"})),
        ("edit", json!({"path": "/work/check/form.py", "old": "a", "new": "b"})),
        ("apply_patch", json!({"changes": [{"op": "write", "path": "mise.toml", "content": "x"}]})),
        ("apply_patch", json!({"changes": [{"op": "move", "path": "answers/a.json", "to": "ci.sh"}]})),
    ] {
        let r = call(&host, "e1", tool, &args).await;
        assert!(r.is_error && link.execs().is_empty(), "{tool} {args}: {}", r.content);
    }
    for (id, tool, args) in [
        ("e2", "read", json!({"path": "samples/a.py"})),
        ("e3", "write", json!({"path": "answers/a.json", "content": "{}"})),
    ] {
        assert!(!call(&host, id, tool, &args).await.is_error, "{tool}");
    }
    assert_eq!(link.execs().len(), 2);
    // The machine's own calls go through the same door, whatever it was that asked for them.
    let exec = NewExec {
        id: Some("m.1".into()),
        worker_id: "w-1".into(),
        tool: "shell".into(),
        input: json!({"command": "python3 samples/a.py"}),
        cwd: None,
        timeout_secs: 60,
        requested_by: "builder-01".into(),
    };
    let cancel = CancellationToken::new();
    let said = HubLink::of_run(&kit.ctx).run(exec.clone(), None, &cancel).await.unwrap();
    assert!(said.is_error && said.content.contains("nothing was run"), "{}", said.content);
    let call = crate::run::gate::ExecCall {
        worker: exec.worker_id,
        id: "m.2".into(),
        tool: exec.tool,
        input: exec.input,
        cwd: None,
        timeout: Duration::from_secs(60),
    };
    let gate = crate::run::gate::HubExec::of_run(&kit.ctx);
    let said = crate::run::gate::GateExec::exec(&gate, call, &cancel).await.unwrap();
    assert!(said.is_error && said.content.contains("nothing was run"), "{}", said.content);
    for id in ["m.1", "m.2"] {
        assert_eq!(kit.ctx.store.exec(id).await.unwrap(), None);
    }
}

#[tokio::test]
async fn apply_patch_and_test_paths_stay_relative_when_the_workspace_is_unknown() {
    let kit = Kit::new().await;
    let link = TestLink::new(None);
    let rules = PathRules::new(None, &["src/**".to_owned()]).unwrap();
    let host = AgentHost::new(
        kit.ctx.clone(),
        Arc::clone(&link) as Arc<dyn WorkerLink>,
        Place::new("w-1", "builder-01", "T-001"),
        rules,
        builder_caller(),
        &[],
    );
    let r =
        call(&host, "e1", "apply_patch", &json!({"changes": [{"op": "write", "path": "src/a.rs", "content": "x"}]}))
            .await;
    assert!(!r.is_error, "{}", r.content);
    let r = call(
        &host,
        "e2",
        "apply_patch",
        &json!({"changes": [{"op": "write", "path": "../T-002/src/a.rs", "content": "x"}]}),
    )
    .await;
    assert!(r.is_error && r.content.contains("workspace"), "{}", r.content);
    let r = call(&host, "e3", "apply_patch", &json!({"diff": "--- /dev/null\n+++ b//etc/passwd\n@@ -0,0 +1 @@\n+x\n"}))
        .await;
    assert!(r.is_error, "{}", r.content);
    let r = call(&host, "e4", "test", &json!({"path": "../builder-02"})).await;
    assert!(r.is_error && r.content.contains("agents/builder-01/T-001"), "{}", r.content);
    let r = call(&host, "e5", "test", &json!({"path": "src"})).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(link.execs().len(), 2, "the valid patch and the valid test call");
}

#[tokio::test]
async fn test_directories_are_checked_against_the_workspace_and_the_tool_gets_its_timeout() {
    let kit = Kit::new().await;
    let link = TestLink::new(None);
    let ws = "/work/agents/builder-01/T-001";
    let rules = PathRules::new(Some(ws.to_owned()), &[]).unwrap();
    let host = AgentHost::new(
        kit.ctx.clone(),
        Arc::clone(&link) as Arc<dyn WorkerLink>,
        Place::new("w-1", "builder-01", "T-001"),
        rules,
        builder_caller(),
        &[],
    );
    let r = call(&host, "e1", "test", &json!({"path": "../builder-02"})).await;
    assert!(r.is_error && r.content.contains(ws), "{}", r.content);
    assert!(link.execs().is_empty());
    let r = call(&host, "e2", "test", &json!({"path": "src", "timeout_secs": 600})).await;
    assert!(!r.is_error, "{}", r.content);
    let execs = link.execs();
    assert_eq!((execs[0].tool.as_str(), execs[0].timeout_secs), ("test", 630));
    let r = call(&host, "e3", "env", &json!({})).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(link.execs()[1].tool, "env");
}

#[tokio::test]
async fn a_worker_that_does_not_report_a_tool_gets_a_clear_refusal_without_an_exec() {
    let kit = Kit::new().await;
    let caps = Capabilities { tools: vec!["read".into(), "write".into()], ..Capabilities::default() };
    let link = TestLink::new(Some(caps));
    let host = AgentHost::new(
        kit.ctx.clone(),
        Arc::clone(&link) as Arc<dyn WorkerLink>,
        Place::new("w-1", "builder-01", "T-001"),
        PathRules::default(),
        builder_caller(),
        &[],
    );
    let r =
        call(&host, "e1", "apply_patch", &json!({"changes": [{"op": "write", "path": "src/a.rs", "content": "x"}]}))
            .await;
    assert!(r.is_error && r.content.contains("does not provide the tool `apply_patch`"), "{}", r.content);
    assert!(r.content.contains("read, write"), "{}", r.content);
    assert!(link.execs().is_empty());
    let r = call(&host, "e2", "read", &json!({"path": "src/a.rs"})).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(link.execs().len(), 1);
}

#[test]
fn a_task_dir_is_under_agents() {
    assert_eq!(task_dir("builder-01", "T-001"), "agents/builder-01/T-001");
}
