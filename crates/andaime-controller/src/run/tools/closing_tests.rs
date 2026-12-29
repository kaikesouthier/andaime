use super::super::testgit::TestGit;
use super::satisfied::{Tried, tried_on_main};
use super::*;
use crate::run::ControllerTool;
use crate::run::host::{LinkError, WorkerLink};
use crate::run::plan::testkit::Kit;
use andaime_core::ToolOutput;
use andaime_proto::Capabilities;
use andaime_store::lease::LeasePolicy;
use andaime_store::{NewTask, ProofResult, TaskState};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A worker that gives each repo action, and the shell, a fixed answer.
#[derive(Default)]
pub(in crate::run::tools) struct Answers {
    by_action: Mutex<HashMap<String, ToolOutput>>,
    asked: Mutex<Vec<String>>,
    /// Whether the worker can show pages.
    look: std::sync::atomic::AtomicBool,
}

impl Answers {
    pub(in crate::run::tools) fn set(&self, action: &str, answer: &Value) {
        self.by_action.lock().unwrap().insert(action.into(), ToolOutput::ok(answer.to_string()));
    }

    fn shell(&self, content: &str, exit_code: i64) {
        let out = ToolOutput { metadata: json!({"exit_code": exit_code}), ..ToolOutput::ok(content) };
        self.by_action.lock().unwrap().insert("shell".into(), out);
    }

    pub(in crate::run::tools) fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

#[async_trait]
impl WorkerLink for Answers {
    fn online(&self) -> Vec<String> {
        vec!["w-1".into()]
    }

    fn worker_caps(&self, _worker: &str) -> Option<Capabilities> {
        let look = self.look.load(std::sync::atomic::Ordering::SeqCst);
        let sandbox = andaime_proto::SandboxCaps { ready: look, ..Default::default() };
        Some(Capabilities { tools: vec!["repo".into(), "look".into()], sandbox, ..Capabilities::default() })
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<Sandbox>,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or(&exec.tool).to_owned();
        self.asked.lock().unwrap().push(action.clone());
        let answer = self.by_action.lock().unwrap().get(&action).cloned();
        Ok(answer.unwrap_or_else(|| ToolOutput::error(format!("no answer for {action}"))))
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

pub(in crate::run::tools) struct World {
    pub(in crate::run::tools) kit: Kit,
    pub(in crate::run::tools) git: TestGit,
    pub(in crate::run::tools) link: Arc<Answers>,
    tool: FinishTool,
    /// Who makes its tasks.
    by: &'static str,
    /// The outcome they work on.
    of: Option<&'static str>,
}

impl World {
    pub(in crate::run::tools) async fn new() -> Self {
        let kit = Kit::new().await;
        let git = TestGit::new(&kit).await;
        kit.add_agent("builder-01").await;
        let link = Arc::new(Answers::default());
        let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
        Self { kit, git, link, tool, by: "", of: None }
    }

    /// A task running under builder-01, whose checkout is clean at `head`.
    pub(in crate::run::tools) async fn task(
        &self,
        kind: &str,
        done_test: &str,
        files: &[&str],
        head: &str,
    ) -> (String, Caller) {
        let ctx = &self.kit.ctx;
        ctx.store.set_agent_work("builder-01", None, None).await.unwrap();
        let data = TaskData {
            done_test: done_test.into(),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            created_by: self.by.into(),
            outcome: self.of.map(str::to_owned),
            ..TaskData::default()
        };
        let task = NewTask {
            key: "k".into(),
            cluster: "core".into(),
            title: "Do it".into(),
            kind: kind.into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: data.clone(),
        };
        let id = ctx.store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
        assert!(ctx.store.dispatch_task(&id, "builder-01", "w-1", data).await.unwrap());
        self.link.set("checkout_status", &json!({"head": head, "clean": true}));
        self.link.set("commit", &json!({"commit": head, "committed": false, "files": []}));
        let role = andaime_agent::Role::Builder;
        (id.clone(), Caller { agent: "builder-01".into(), session: 1, role, task: Some(id) })
    }

    pub(in crate::run::tools) async fn finish(&self, caller: &Caller, exec: &str, more: Value) -> HostResult {
        let mut args = json!({"summary": "s", "done": "d", "confidence": "high", "tests": ""});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        self.tool.call(&self.kit.ctx, caller, exec, &args).await
    }

    pub(in crate::run::tools) async fn row(&self, id: &str) -> TaskRow {
        self.kit.ctx.store.task(id).await.unwrap().unwrap()
    }

    async fn gate_is_empty(&self) -> bool {
        self.kit.ctx.store.gate_rows(self.kit.ctx.run_id, 10).await.unwrap().is_empty()
    }
}

const SATISFIED: &str = "already_satisfied";

#[tokio::test]
async fn an_empty_branch_gets_the_same_answer_whether_main_moved_or_not() {
    let w = World::new().await;
    let cut = w.git.rev("main").unwrap();
    let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &cut).await;
    w.git.push(&cut, &format!("task/{id}"));
    for exec in ["c1", "c2"] {
        let r = w.finish(&caller, exec, json!({})).await;
        assert!(r.is_error && !r.end, "{}", r.content);
        for named in ["no changes were committed", SATISFIED, "blocked"] {
            assert!(r.content.contains(named), "{named}: {}", r.content);
        }
        assert_eq!(w.row(&id).await.state, TaskState::Running);
        // The second time main moved on, twice, since the branch was cut.
        w.git.land("src/b.rs", exec).await;
        w.git.land("src/c.rs", exec).await;
    }
    assert!(w.gate_is_empty().await);
}

#[tokio::test]
async fn numbers_the_owner_could_not_be_shown_do_not_end_a_task() {
    let w = World::new().await;
    let main = w.git.rev("main").unwrap();
    let file = crate::run::results::PROGRESS;
    let good =
        r#"{"version": 1, "title": "Cases", "measured": "2026-12-01", "numbers": [{"label": "Ready", "value": 4}]}"#;
    let (id, caller) = w.task("build", "pytest tests/a.py", &["docs/**"], &main).await;
    let try_with = async |exec: &str, text: &str| {
        let head = w.git.commit_on(&main, &format!("task/{id}"), file, text);
        w.link.set("checkout_status", &json!({"head": head, "clean": true}));
        w.link.set("commit", &json!({"commit": head, "committed": false, "files": [file]}));
        w.finish(&caller, exec, json!({})).await
    };
    let refused = try_with("c1", r#"{"version": 1, "titel": "Cases"}"#).await;
    assert!(refused.is_error && !refused.end, "{}", refused.content);
    for named in [file, "unknown field `titel`", "read_skill", "`results`"] {
        assert!(refused.content.contains(named), "{named}: {}", refused.content);
    }
    assert_eq!(w.row(&id).await.state, TaskState::Running);
    let taken = try_with("c2", good).await;
    assert!(!taken.content.contains("cannot be shown"), "{}", taken.content);
}

#[tokio::test]
async fn a_change_to_a_page_is_finished_only_by_an_agent_that_saw_it() {
    let w = World::new().await;
    let (_, caller) = w.task("build", "pytest tests/test_a.py", &["site/**"], &"a".repeat(40)).await;
    w.link.look.store(true, std::sync::atomic::Ordering::SeqCst);
    let ctx = &w.kit.ctx;
    let worker = crate::hub::testing::enroll(&ctx.store).await;
    let caps = || w.link.worker_caps("w-1");
    let css = vec!["site/chrome.css".to_owned()];
    let asked = async |changed: &[String]| unseen(ctx, &caller, caps().as_ref(), changed).await.unwrap();
    let mut turn = 0;
    let mut called = async |tool: &str, input: Value, out: ToolOutput| {
        turn += 1;
        let id = format!("builder-01.1.{turn}.0");
        let new = NewExec {
            id: Some(id.clone()),
            worker_id: worker.clone(),
            tool: tool.into(),
            input,
            cwd: None,
            timeout_secs: 60,
            requested_by: "builder-01".into(),
        };
        ctx.store.create_exec(new).await.unwrap();
        ctx.store.finish_exec(&id, &out, 1).await.unwrap();
    };
    let seen = || ToolOutput::ok("two views").with_metadata(json!({"looked": true}));

    assert!(asked(&["src/main.rs".to_owned()]).await.is_none(), "nothing of it shows on a page");
    let refused = asked(&css).await.unwrap();
    assert!(refused.is_error && !refused.end && refused.content.contains("site/chrome.css"), "{refused:?}");

    called("edit", json!({"path": "site/chrome.css"}), ToolOutput::ok("ok")).await;
    called("look", json!({"pages": ["/"]}), seen()).await;
    called("edit", json!({"path": "README.md"}), ToolOutput::ok("ok")).await;
    assert!(asked(&css).await.is_none(), "it looked after its last change to the page");
    called("edit", json!({"path": "/work/T-1/site/chrome.css"}), ToolOutput::ok("ok")).await;
    assert!(asked(&css).await.is_some(), "the page changed since");

    // A page that cannot be shown does not hold the agent for ever: the audit decides.
    called("look", json!({}), ToolOutput::error("the build failed")).await;
    assert!(asked(&css).await.is_some());
    called("look", json!({}), ToolOutput::error("the build failed")).await;
    assert!(asked(&css).await.is_none());

    w.link.look.store(false, std::sync::atomic::Ordering::SeqCst);
    called("edit", json!({"path": "site/chrome.css"}), ToolOutput::ok("ok")).await;
    assert!(asked(&css).await.is_none(), "a worker without `look` cannot be asked for it");
}

#[tokio::test]
async fn a_satisfied_task_closes_when_its_done_test_passes_on_main() {
    let w = World::new().await;
    let cut = w.git.rev("main").unwrap();
    let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &cut).await;
    w.git.push(&cut, &format!("task/{id}"));
    let main = w.git.land("src/b.rs", "y = 2\n").await;
    w.link.set("sync", &json!({"merged": true, "head": main, "clean": true, "conflicts": []}));

    // A reason is needed, and the done-test must pass: neither ends the task.
    let r = w.finish(&caller, "c1", json!({"outcome": SATISFIED})).await;
    assert!(r.is_error && r.content.contains("reason"), "{}", r.content);
    let claim = json!({"outcome": SATISFIED, "reason": "T-9 did it in src/b.rs"});
    for (output, code, why) in [
        ("test result: FAILED. 1 passed; 2 failed;", 1, "exited with 1"),
        ("test result: ok. 0 passed; 0 failed;", 0, "ran no test"),
    ] {
        w.link.shell(output, code);
        let r = w.finish(&caller, "c2", claim.clone()).await;
        assert!(r.is_error && !r.end && r.content.contains(why), "{}", r.content);
        assert_eq!(w.row(&id).await.state, TaskState::Running);
    }

    w.link.asked();
    w.link.shell("3 passed", 0);
    let r = w.finish(&caller, "c3", claim).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!(w.link.asked(), ["checkout_status", "sync", "shell"], "it commits nothing");
    let row = w.row(&id).await;
    assert_eq!(row.state, TaskState::Merged);
    let result = row.data.result.unwrap();
    assert_eq!(result["outcome"], SATISFIED);
    assert_eq!((result["commit"].as_str(), result["output"].as_str()), (Some(main.as_str()), Some("3 passed")));
    assert!(w.gate_is_empty().await && w.git.rev(&format!("task/{id}")).is_none());
    let events = w.kit.ctx.store.recent_events(10).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("closed without the gate")), "{events:?}");
}

/// What the critic named was no fault: its task has no done-test, and nobody has to decide about it.
#[tokio::test]
async fn a_suggested_task_may_end_without_a_change() {
    let w = World { by: andaime_store::FOR_LOOKS, ..World::new().await };
    let main = w.git.rev("main").unwrap();
    let (id, caller) = w.task("build", "", &[], &main).await;
    w.link.set("sync", &json!({"merged": true, "head": main, "clean": true, "conflicts": []}));
    w.link.asked();
    let claim = json!({"outcome": SATISFIED, "reason": "the order is read by its customer, src/pay.rs:9"});
    let r = w.finish(&caller, "c1", claim.clone()).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!(w.link.asked(), ["checkout_status", "sync"], "there is no test to run");
    assert_eq!(w.row(&id).await.state, TaskState::Merged);
    assert!(w.gate_is_empty().await);
    let events = w.kit.ctx.store.recent_events(10).await.unwrap();
    assert!(events.iter().any(|e| e.detail.contains("read by its customer")), "{events:?}");

    // One that changed something has to say so.
    let (id, caller) = w.task("build", "", &[], &main).await;
    w.link.set("checkout_status", &json!({"head": main, "clean": false}));
    let r = w.finish(&caller, "c2", claim).await;
    assert!(r.is_error && r.content.contains("uncommitted changes"), "{}", r.content);

    // Handed back, it waits for the critic and not for the overseer.
    let mut told = w.kit.ctx.events.subscribe();
    let r = w.finish(&caller, "c3", json!({"outcome": "blocked", "reason": "it needs a decision"})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!(w.row(&id).await.state, TaskState::Paused);
    while let Ok(event) = told.try_recv() {
        assert!(!matches!(event, RunEvent::Escalation { .. }), "{event:?}");
    }
}

/// The machine tries an outcome on main itself. That says whether a step works there already, and
/// nobody has to be asked.
#[tokio::test]
async fn a_task_of_an_outcome_ends_by_what_its_trial_on_main_found() {
    let w = World { of: Some("RUN"), ..World::new().await };
    let store = w.kit.ctx.store.clone();
    let step = |says: &str| andaime_store::OutcomeStep { says: says.into(), ..Default::default() };
    let data = andaime_store::OutcomeData {
        says: "It tells me what is broken".into(),
        steps: vec![step("I start it"), step("It prints what is broken"), step("It ends")],
        ..Default::default()
    };
    store.put_outcome("demo", "RUN", 1, data).await.unwrap();
    let main = w.git.rev("main").unwrap();
    w.link.set("sync", &json!({"merged": true, "head": main, "clean": true, "conflicts": []}));
    let tried = async |green: u32, result: ProofResult, commit: &str| {
        let run = andaime_store::NewProofRun {
            project: "demo".into(),
            outcome: "RUN".into(),
            proof: 1,
            recipe: 1,
            commit: commit.into(),
            worker: "w-1".into(),
            task: None,
            result,
            green,
            detail: "it printed nothing".into(),
            log: String::new(),
            began: 1,
            ms: 1,
        };
        store.add_proof_run(run).await.unwrap();
    };
    let (id, caller) = w.task("build", "", &[], &main).await;
    let row = w.row(&id).await;
    let ends = async |title: &str| {
        tried_on_main(&w.kit.ctx, &TaskRow { title: title.to_owned(), ..row.clone() }).await.unwrap()
    };
    assert_eq!(ends("RUN step 2: It prints").await, None, "it was never tried");

    tried(1, ProofResult::Wrong, &main).await;
    let Some(Tried::NotYet(told)) = ends("RUN step 2: It prints").await else { panic!("step 2 is broken") };
    assert!(told.contains("step 2 did not work") && told.contains("it printed nothing"), "{told}");
    assert_eq!(ends("RUN step 1: I start it").await, Some(Tried::Ends));
    assert!(matches!(ends("RUN goes back").await, Some(Tried::NotYet(_))), "all of it counts then");
    tried(2, ProofResult::Wrong, &main).await;
    tried(0, ProofResult::Broken, &main).await;
    assert_eq!(ends("RUN step 2: It prints").await, Some(Tried::Ends), "a broken test says nothing");
    assert!(matches!(ends("RUN step 3: It ends").await, Some(Tried::NotYet(_))));
    let elsewhere = "a".repeat(40);
    tried(2, ProofResult::Wrong, &elsewhere).await;
    assert_eq!(ends("RUN step 3: It ends").await, Some(Tried::Ends), "main moved since it was tried");

    // The whole way: refused while main does not do it, closed without a change once it does.
    tried(2, ProofResult::Wrong, &main).await;
    let claim = json!({"outcome": SATISFIED, "reason": "main prints it"});
    let r = w.finish(&caller, "c1", claim.clone()).await;
    assert!(r.is_error && !r.end && r.content.contains("main does not do it yet"), "{}", r.content);
    assert_eq!(w.row(&id).await.state, TaskState::Running);
    tried(3, ProofResult::Green, &main).await;
    w.link.asked();
    let r = w.finish(&caller, "c2", claim).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!(w.link.asked(), ["checkout_status", "sync"], "there is no test to run");
    assert_eq!(w.row(&id).await.state, TaskState::Merged);
}

#[tokio::test]
async fn work_of_its_own_is_not_closed_as_satisfied() {
    let w = World::new().await;
    let cut = w.git.rev("main").unwrap();
    let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &cut).await;
    let claim = json!({"outcome": SATISFIED, "reason": "it is there"});
    w.link.set("checkout_status", &json!({"head": cut, "clean": false}));
    let r = w.finish(&caller, "c1", claim.clone()).await;
    assert!(r.is_error && r.content.contains("has uncommitted changes, so"), "{}", r.content);
    let files: Vec<String> = (0..10).map(|n| format!("src/{n}.rs")).collect();
    w.link.set("checkout_status", &json!({"head": cut, "clean": false, "changed": files, "changed_count": 31}));
    let r = w.finish(&caller, "c1b", claim.clone()).await;
    assert!(r.content.contains("uncommitted changes (src/0.rs, src/1.rs,"), "{}", r.content);
    assert!(r.content.contains("src/7.rs and 23 more), so"), "{}", r.content);

    let own = w.git.commit_on(&cut, &format!("task/{id}"), "src/b.rs", "y = 2\n");
    for head in [&own, &cut] {
        // In the checkout, or only pushed from an earlier one.
        w.link.set("checkout_status", &json!({"head": head, "clean": true}));
        let r = w.finish(&caller, "c2", claim.clone()).await;
        assert!(r.is_error && r.content.contains("commits that main does not have"), "{}", r.content);
    }
    assert_eq!(w.row(&id).await.state, TaskState::Running);
}

#[tokio::test]
async fn a_done_test_that_proves_nothing_hands_the_task_to_the_overseer() {
    let w = World::new().await;
    let main = w.git.rev("main").unwrap();
    // None, a placeholder, and the project's own done-test (`pytest` in the kit).
    for done_test in ["", "true", " pytest "] {
        let (id, caller) = w.task("build", done_test, &["src/**"], &main).await;
        let mut events = w.kit.ctx.events.subscribe();
        w.link.asked();
        let r = w.finish(&caller, &format!("{id}.c"), json!({"outcome": SATISFIED, "reason": "see src/a.rs"})).await;
        assert!(!r.is_error && r.end, "{done_test:?}: {}", r.content);
        assert!(!w.link.asked().contains(&"shell".to_owned()), "{done_test:?}: a pass would say nothing");
        let row = w.row(&id).await;
        assert_eq!((row.state, row.owner.as_deref()), (TaskState::Paused, None), "{done_test:?}");
        let failure = row.data.last_failure.unwrap();
        assert!(failure.reason.contains("see src/a.rs"), "{failure:?}");
        let mut asked = String::new();
        while let Ok(event) = events.try_recv() {
            if let RunEvent::Escalation { reason, .. } = event {
                asked = reason;
            }
        }
        assert!(asked.contains(&id) && asked.contains("retire"), "{asked}");
    }
}

#[tokio::test]
async fn a_blocked_task_goes_back_with_its_reason_and_its_work() {
    let w = World::new().await;
    let main = w.git.rev("main").unwrap();
    let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &main).await;
    w.link.asked();
    let r = w.finish(&caller, "c1", json!({"outcome": "blocked", "reason": "the API it names is gone"})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!(w.link.asked(), ["checkout_status", "commit"], "what there is so far is pushed");
    let row = w.row(&id).await;
    assert_eq!((row.state, row.owner.as_deref()), (TaskState::Paused, None));
    let failure = row.data.last_failure.unwrap();
    assert_eq!((failure.cause.as_str(), failure.reason.as_str()), ("blocked", "the API it names is gone"));
    let r = w.finish(&caller, "c2", json!({"outcome": "stuck", "reason": "x"})).await;
    assert!(r.end, "the task is not its own any more: {}", r.content);
}

#[tokio::test]
async fn finish_ends_the_session_of_a_task_that_was_taken_away() {
    let w = World::new().await;
    let main = w.git.rev("main").unwrap();
    let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &main).await;
    w.kit.ctx.store.set_task_state(&id, TaskState::Ready, None).await.unwrap();
    let r = w.finish(&caller, "c1", json!({})).await;
    assert!(r.is_error && r.end, "{}", r.content);
    assert!(r.content.contains("not running under you") && !r.content.contains("again"), "{}", r.content);
    assert_eq!(w.row(&id).await.state, TaskState::Ready);
}

#[tokio::test]
async fn research_documents_wait_for_their_landing_and_anything_else_goes_to_the_gate() {
    for policy in [LeasePolicy::Legacy, LeasePolicy::Optimistic] {
        research_lands_or_goes_to_the_gate(policy).await;
    }
}

async fn research_lands_or_goes_to_the_gate(policy: LeasePolicy) {
    let mut w = World::new().await;
    let mut settings = (*w.kit.ctx.settings).clone();
    settings.lease_policy = policy;
    w.kit.ctx.settings = Arc::new(settings);
    let main = w.git.rev("main").unwrap();
    let commit = |id: &str, file: &str| {
        let head = w.git.commit_on(&main, &format!("task/{id}"), file, "# Found\n");
        w.link.set("commit", &json!({"commit": head, "committed": true, "files": [file]}));
        head
    };
    let patch = |added: &str| {
        let patch = format!(
            "diff --git a/x b/x\nnew file mode 100644\n--- /dev/null\n+++ b/docs/a.md\n@@ -0,0 +1 @@\n+{added}\n"
        );
        json!({"patch": patch, "truncated": false})
    };

    let (id, caller) = w.task("research", "", &["docs/**"], &main).await;
    let head = commit(&id, "docs/a.md");
    w.link.set("diff", &patch("the token is ghp_0123456789abcdefghijABCDEFGHIJ012345"));
    let r = w.finish(&caller, "c1", json!({})).await;
    assert!(r.is_error && !r.end && r.content.contains("docs/a.md line 1"), "{}", r.content);
    assert!(!r.content.contains("ghp_"), "the answer does not repeat it: {}", r.content);
    w.link.set("diff", &patch("# Found"));
    let r = w.finish(&caller, "c2", json!({})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let row = w.row(&id).await;
    assert_eq!((row.state, row.data.actual_files.as_slice()), (TaskState::Gate, &["docs/a.md".to_owned()][..]));
    assert_eq!(row.data.result.unwrap()["commit"].as_str(), Some(head.as_str()));
    let waiting = w.kit.ctx.store.research_waiting(w.kit.ctx.run_id).await.unwrap();
    assert_eq!(waiting.iter().map(|(id, _)| id).collect::<Vec<_>>(), [&id]);
    assert!(w.gate_is_empty().await);
    let events = w.kit.ctx.store.recent_events(20).await.unwrap();
    assert!(events.iter().all(|e| e.kind != "lease"), "it wrote what it declared: {events:?}");

    // A file that is no document takes the usual way.
    let (id, caller) = w.task("research", "", &["tools/**"], &main).await;
    commit(&id, "tools/probe.py");
    let r = w.finish(&caller, "c3", json!({})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!(w.kit.ctx.store.gate_rows(w.kit.ctx.run_id, 10).await.unwrap().len(), 1);
    assert_eq!(w.row(&id).await.state, TaskState::Gate);

    // Notes only: nothing to commit, nothing to wait for.
    let (id, caller) = w.task("research", "", &[], &main).await;
    w.link.asked();
    assert!(w.finish(&caller, "c4", json!({})).await.end);
    assert!(w.link.asked().is_empty());
    assert_eq!(w.row(&id).await.state, TaskState::Merged);
}
