use super::*;
use crate::run::gate::settle;
use crate::run::host::LinkError;
use crate::run::plan::testkit::Kit;
use crate::run::tools::testgit::TestGit;
use crate::run::{Check, RunSettings};
use andaime_core::ToolOutput;
use andaime_proto::{Capabilities, Sandbox, SandboxCaps};
use andaime_store::{NewExec, NewGateBatchEntry, NewTask, TaskData, TaskState};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::json;
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// A worker that merges for real and whose checks exit as told.
struct MergingWorker {
    git: TestGit,
    exit_code: i64,
    /// What the worker says of its sandboxes.
    sandbox: Mutex<SandboxCaps>,
    /// A file that fails the check wherever it is, and whether the output names it.
    bad: Mutex<Option<(&'static str, bool)>>,
    /// What the check's environment is missing, as the worker says it.
    no_tools: Mutex<Option<&'static str>>,
    /// The commit each check ran on, in the order they ran.
    checked: Mutex<Vec<String>>,
    /// The folders made, by merges and checkouts, and those a sandboxed check ran in.
    dirs: Mutex<[Vec<String>; 2]>,
    merges: Mutex<usize>,
}

#[async_trait]
impl WorkerLink for MergingWorker {
    fn online(&self) -> Vec<String> {
        vec!["w-1".into()]
    }

    fn worker_caps(&self, _worker: &str) -> Option<Capabilities> {
        Some(Capabilities { sandbox: self.sandbox.lock().unwrap().clone(), ..Capabilities::default() })
    }

    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<Sandbox>,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        if exec.tool == "shell" {
            let dir = sandbox.expect("the project's checks run in the checkout's sandbox").dir;
            assert_eq!(exec.cwd.as_ref(), Some(&dir));
            self.dirs.lock().unwrap()[1].push(dir);
            if let Some(why) = *self.no_tools.lock().unwrap() {
                let metadata = json!({"environment": why});
                return Ok(ToolOutput { metadata, ..ToolOutput::error("node could not be installed") });
            }
            let head = self.git.git(&["rev-parse", "HEAD"]);
            let bad = self.bad.lock().unwrap().filter(|(file, _)| self.git.files(&head).iter().any(|f| f == file));
            let said = bad.filter(|(_, named)| *named).map_or("ran", |(file, _)| file);
            let code = if bad.is_some() { 1 } else { self.exit_code };
            self.checked.lock().unwrap().push(head);
            return Ok(ToolOutput { metadata: json!({"exit_code": code}), ..ToolOutput::ok(said) });
        }
        assert!(sandbox.is_none(), "the repo tool works on a checkout from outside");
        let part = |key: &str| exec.input[key].as_str().unwrap().to_owned();
        self.dirs.lock().unwrap()[0].push(part("dir"));
        if part("action") == "checkout_commit" {
            self.git.git(&["checkout", "--quiet", "--force", "--detach", &part("commit")]);
            return Ok(ToolOutput::ok("{}"));
        }
        *self.merges.lock().unwrap() += 1;
        let merged = self.git.merge(&part("branch"), &part("into"), &part("gate_branch"));
        let answer = match merged {
            Ok([base, head, commit]) => json!({
                "merged": true, "no_op": base == commit, "base": base, "head": head, "commit": commit, "conflicts": [],
            }),
            Err(files) => json!({"merged": false, "conflicts": files}),
        };
        Ok(ToolOutput::ok(answer.to_string()))
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

struct World {
    kit: Kit,
    worker: Arc<MergingWorker>,
    lander: Lander,
}

impl World {
    async fn new(exit_code: i64) -> Self {
        let kit = Kit::new().await;
        let git = TestGit::new(&kit).await;
        let worker = Arc::new(MergingWorker {
            git,
            exit_code,
            sandbox: Mutex::new(SandboxCaps { ready: true, gate: true, ..SandboxCaps::default() }),
            bad: Mutex::default(),
            no_tools: Mutex::default(),
            checked: Mutex::default(),
            dirs: Mutex::default(),
            merges: Mutex::default(),
        });
        let check = Check { name: "ci".into(), command: "sh ./ci.sh".into(), timeout_secs: 60, ..Check::default() };
        let sandbox = Some(crate::sandbox::SandboxPlan {
            image: crate::sandbox::DEFAULT_IMAGE.into(),
            cpus: 2.0,
            memory_mb: 4096,
            pids: 512,
            profiles: crate::sandbox::NetProfile::built_in(),
            gate: crate::sandbox::GateSandbox::default(),
        });
        let settings = RunSettings { checks: vec![check], sandbox, ..(*kit.ctx.settings).clone() };
        let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
        let lander = Lander::new(ctx, Arc::clone(&worker) as Arc<dyn WorkerLink>, Arc::default());
        Self { kit, worker, lander }
    }

    /// A research task that ended with `file` on its branch, cut from main now.
    async fn ended(&self, n: usize, file: &str, content: &str) -> String {
        let store = &self.kit.ctx.store;
        let run = self.kit.ctx.run_id;
        let policy = self.kit.ctx.settings.lease_policy;
        let agent = format!("builder-0{n}");
        self.kit.add_agent(&agent).await;
        let data = TaskData { files: vec![file.into()], ..TaskData::default() };
        let task = NewTask {
            key: "k".into(),
            cluster: "core".into(),
            title: format!("Question {n}"),
            kind: "research".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: data.clone(),
        };
        let id = store.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0);
        assert!(store.dispatch_task(&id, &agent, "w-1", data).await.unwrap());
        let main = self.main();
        let head = self.worker.git.commit_on(&main, &format!("task/{id}"), file, content);
        store.hold_research(run, &id, &agent, &json!({ COMMIT: head }), &[file.to_owned()], policy).await.unwrap();
        id
    }

    /// A task that passed the gate's checks on main and waits to land, and that main.
    async fn passed_the_gate(&self) -> (NewGateBatchEntry, String) {
        let (store, run, main) = (&self.kit.ctx.store, self.kit.ctx.run_id, self.main());
        let task = NewTask {
            key: "g".into(),
            cluster: "core".into(),
            title: "In the gate".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData::default(),
        };
        let task_id = store.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0);
        assert!(store.claim_task(&task_id, "builder-09", TaskData::default()).await.unwrap());
        let gate_id = store.gate_enter(run, &task_id).await.unwrap();
        let carry = andaime_store::AttemptCarry::default();
        let claimed = store.claim_gate_attempt(gate_id, 0, 0, "w-1", "gate-attempts/p/1", "gate/x", "fp", "", carry);
        let attempt_id = claimed.await.unwrap().unwrap().id;
        assert!(store.attempt_record_candidate(attempt_id, &main, "head", "merged", "tree").await.unwrap());
        let timings = andaime_store::AttemptTimings::default();
        assert!(store.attempt_ready(attempt_id, &[], None, None, None, &timings).await.unwrap());
        (NewGateBatchEntry { gate_id, attempt_id, task_id, rank: 0 }, main)
    }

    fn main(&self) -> String {
        self.worker.git.rev("main").unwrap()
    }

    /// How many checks ran on main itself, and how many on documents.
    fn checks(&self, main: &str) -> (usize, usize) {
        let checked = self.worker.checked.lock().unwrap();
        let on_main = checked.iter().filter(|c| *c == main).count();
        (on_main, checked.len() - on_main)
    }

    /// The folders that wait to be removed from the worker.
    async fn to_clean(&self) -> Vec<String> {
        let queues = settle::all_cleanup_queues(&self.kit.ctx).await.unwrap();
        queues.into_iter().flat_map(|(_, queue)| queue).map(|item| item.dir).collect()
    }

    async fn state(&self, id: &str) -> TaskState {
        self.kit.ctx.store.task(id).await.unwrap().unwrap().state
    }

    async fn queued(&self) -> Vec<String> {
        let rows = self.kit.ctx.store.gate_rows(self.kit.ctx.run_id, 10).await.unwrap();
        let mut ids: Vec<String> = rows.into_iter().map(|r| r.task_id).collect();
        ids.sort();
        ids
    }
}

#[tokio::test]
async fn research_lands_together_after_one_check_and_without_the_gate() {
    let mut w = World::new(0).await;
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    let b = w.ended(2, "docs/b.md", "# B\n").await;
    w.lander.pass(now_ms()).await.unwrap();

    let main = w.main();
    assert_eq!(w.worker.git.files(&main), ["docs/a.md", "docs/b.md", "src/a.rs"]);
    assert_eq!(*w.worker.checked.lock().unwrap(), std::slice::from_ref(&main), "one check, on what landed");
    for id in [&a, &b] {
        let row = w.kit.ctx.store.task(id).await.unwrap().unwrap();
        assert_eq!(row.state, TaskState::Merged);
        assert_eq!(row.data.result.unwrap()["landed"].as_str(), Some(main.as_str()));
        assert!(w.worker.git.rev(&format!("task/{id}")).is_none(), "its branch is gone");
    }
    assert!(w.queued().await.is_empty());
    assert!(w.kit.ctx.repos.branches("demo", BRANCHES).await.unwrap().is_empty());
    let dirs = w.worker.dirs.lock().unwrap().clone();
    assert_eq!((dirs[0][0].as_str(), dirs[0].len()), (dirs[1][0].as_str(), 2), "merged and checked in one folder");
    assert_eq!(w.to_clean().await, dirs[1], "which goes when they landed");
}

#[tokio::test]
async fn documents_that_turn_the_projects_check_red_stay_off_main() {
    let mut w = World::new(0).await;
    *w.worker.bad.lock().unwrap() = Some(("docs/a.md", false));
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    let main = w.main();
    w.lander.pass(now_ms()).await.unwrap();
    assert_eq!((w.main(), w.queued().await, w.state(&a).await), (main.clone(), vec![a], TaskState::Gate));
    assert_eq!(w.checks(&main), (1, 1), "main passes without it, so it is at fault");
    // It is the gate's now.
    w.lander.pass(now_ms()).await.unwrap();
    assert_eq!(w.checks(&main), (1, 1));
}

/// Every task used to be sent to the gate one by one when main itself failed the check.
#[tokio::test]
async fn research_waits_while_main_fails_the_check_by_itself() {
    let mut w = World::new(0).await;
    *w.worker.bad.lock().unwrap() = Some(("src/a.rs", false));
    let ids = [w.ended(1, "docs/a.md", "# A\n").await, w.ended(2, "docs/b.md", "# B\n").await];
    let red = w.main();
    w.lander.pass(now_ms()).await.unwrap();
    w.lander.pass(now_ms()).await.unwrap();
    assert_eq!((w.checks(&red), w.queued().await.len()), ((1, 1), 0), "nothing is tried again on the same main");
    let dirs = w.worker.dirs.lock().unwrap()[1].clone();
    assert_eq!(w.to_clean().await.len(), 2);
    assert!(w.to_clean().await.iter().all(|d| dirs.contains(d)), "neither checkout stays behind");
    w.lander.pass(now_ms() + RED_MAIN_MS).await.unwrap();
    assert_eq!(w.checks(&red), (2, 2), "it may have been a passing trouble");

    // Main moves on, and passes.
    *w.worker.bad.lock().unwrap() = None;
    w.worker.git.land("src/b.rs", "y = 2\n").await;
    w.lander.pass(now_ms()).await.unwrap();
    for id in &ids {
        assert_eq!(w.state(id).await, TaskState::Merged);
    }
}

#[tokio::test]
async fn a_worker_without_the_declared_tools_is_not_the_documents_fault() {
    let mut w = World::new(0).await;
    *w.worker.no_tools.lock().unwrap() = Some("unavailable");
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    let e = w.lander.pass(now_ms()).await.unwrap_err();
    assert!(matches!(&e, LandError::Worker(why) if why.contains("declared tools")), "{e}");
    assert_eq!((w.queued().await.len(), w.to_clean().await.len()), (0, 1), "it waits, and its folder goes");
    w.lander.pass(now_ms() + GIVE_UP_MS).await.unwrap();
    assert_eq!(w.queued().await, [a], "but not for ever");
}

/// A worker whose gate sandboxes are not ready, or an older one that cannot run them, never gets the
/// project's checks as the worker itself: the documents wait for the gate instead.
#[tokio::test]
async fn documents_do_not_land_when_no_worker_can_run_the_checks_in_a_sandbox() {
    let mut w = World::new(0).await;
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    for caps in [
        SandboxCaps::default(),
        SandboxCaps {
            ready: false,
            gate: true,
            problem: Some("Docker does not answer: daemon down".into()),
            ..SandboxCaps::default()
        },
    ] {
        *w.worker.sandbox.lock().unwrap() = caps.clone();
        let e = w.lander.pass(now_ms()).await.unwrap_err();
        assert!(matches!(&e, LandError::Worker(why) if why.contains("run a checkout in a sandbox")), "{e}");
        assert!(w.worker.checked.lock().unwrap().is_empty(), "no check ran bare: {caps:?}");
        assert_eq!(w.state(&a).await, TaskState::Gate, "it waits for the gate: {caps:?}");
        assert!(w.to_clean().await.is_empty(), "nothing was checked in, so nothing was made: {caps:?}");
    }
    *w.worker.sandbox.lock().unwrap() = SandboxCaps { ready: true, gate: true, ..SandboxCaps::default() };
    w.lander.pass(now_ms()).await.unwrap();
    assert_eq!(w.state(&a).await, TaskState::Merged, "a ready worker checks and lands it");
}

/// One bad document among many used to send all of them through the gate, one by one. Lands four
/// with the third at fault, and returns how many checks that took.
async fn checks_until_all_but_the_bad_one_landed(named: bool) -> usize {
    const FILES: [&str; 4] = ["docs/1.md", "docs/2.md", "docs/3.md", "docs/4.md"];
    let mut w = World::new(0).await;
    *w.worker.bad.lock().unwrap() = Some((FILES[2], named));
    let mut ids = Vec::new();
    for (n, file) in FILES.iter().enumerate() {
        ids.push(w.ended(n + 1, file, "# A question\n").await);
    }
    while !w.kit.ctx.store.research_waiting(w.kit.ctx.run_id).await.unwrap().is_empty() {
        w.lander.pass(now_ms()).await.unwrap();
    }
    assert_eq!(w.queued().await, [ids[2].clone()]);
    assert_eq!(w.worker.git.files(&w.main()), ["docs/1.md", "docs/2.md", "docs/4.md", "src/a.rs"]);
    assert!(w.lander.suspects.is_empty());
    w.worker.checked.lock().unwrap().len()
}

#[tokio::test]
async fn a_document_the_failed_check_names_goes_to_the_gate_and_the_rest_lands() {
    assert_eq!(checks_until_all_but_the_bad_one_landed(true).await, 2, "all four, then without it");
}

#[tokio::test]
async fn a_bad_document_nobody_names_is_found_by_halving() {
    assert_eq!(
        checks_until_all_but_the_bad_one_landed(false).await,
        5,
        "all, main, the first two, the third, the last"
    );
}

#[tokio::test]
async fn checked_documents_go_onto_a_newer_main_with_one_merge() {
    let mut w = World::new(0).await;
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    let b = w.ended(2, "docs/b.md", "# B\n").await;
    let waiting = w.kit.ctx.store.research_waiting(w.kit.ctx.run_id).await.unwrap();
    w.lander.checked = w.lander.check(&waiting).await.unwrap();
    let landed = w.worker.git.land("src/b.rs", "y = 2\n").await;
    *w.worker.merges.lock().unwrap() = 0;
    w.lander.pass(now_ms()).await.unwrap();
    let main = w.main();
    assert_eq!(w.worker.git.files(&main), ["docs/a.md", "docs/b.md", "src/a.rs", "src/b.rs"]);
    assert_eq!(w.worker.git.git(&["rev-parse", &format!("{main}^1")]), landed);
    assert_eq!((*w.worker.merges.lock().unwrap(), w.worker.checked.lock().unwrap().len()), (1, 1));
    assert_eq!((w.state(&a).await, w.state(&b).await), (TaskState::Merged, TaskState::Merged));
}

#[tokio::test]
async fn a_conflict_or_a_changed_branch_goes_to_the_gate_and_the_rest_lands() {
    let mut w = World::new(0).await;
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    let b = w.ended(2, "docs/b.md", "# B\n").await;
    let c = w.ended(3, "docs/c.md", "# C\n").await;
    w.worker.git.land("docs/a.md", "# Another A\n").await;
    // Something pushed to the branch after `finish` looked through it.
    let head = w.worker.git.rev(&format!("task/{b}")).unwrap();
    w.worker.git.commit_on(&head, &format!("task/{b}"), "src/a.rs", "x = 2\n");
    w.lander.pass(now_ms()).await.unwrap();
    w.lander.pass(now_ms()).await.unwrap();
    assert_eq!(w.queued().await, [a, b]);
    assert_eq!(w.state(&c).await, TaskState::Merged);
    assert_eq!(w.worker.git.files(&w.main()), ["docs/a.md", "docs/c.md", "src/a.rs"]);
    assert_eq!(w.worker.git.git(&["show", "main:src/a.rs"]), "x = 1");
}

/// Where what passed the gate stays passed, neither attempts nor the batches that are checked mind
/// that main moves: documents wait for nobody.
#[tokio::test]
async fn beside_work_that_stays_passed_research_lands_at_once() {
    let mut w = World::new(0).await;
    let settings = RunSettings { gate_batch_size: 4, ..(*w.lander.ctx.settings).clone() };
    w.lander.ctx.settings = Arc::new(settings);
    let (store, run) = (w.kit.ctx.store.clone(), w.kit.ctx.run_id);
    let (member, base) = w.passed_the_gate().await;
    let members = [member];
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    let batch = store.create_gate_batch(run, &base, "fp", "w-1", "gate-batches/p/", "x", &members);
    let batch = batch.await.unwrap().unwrap();

    w.lander.pass(now_ms() + GROUP_WAIT_MS).await.unwrap();
    assert_eq!((w.state(&a).await, w.checks(&base)), (TaskState::Merged, (0, 1)));
    assert_ne!(w.main(), base);
    let batch = store.gate_batch(batch.id).await.unwrap().unwrap();
    assert!(batch.state.is_active(), "what is checked goes on");
}

#[tokio::test]
async fn a_landing_cut_short_before_its_books_is_finished_later() {
    let mut w = World::new(0).await;
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    let [_, _, commit] = w.worker.git.merge(&format!("task/{a}"), "main", "gate/research.x").unwrap();
    w.worker.git.move_main(&commit).await;
    w.lander.pass(now_ms()).await.unwrap();
    assert_eq!((w.main(), w.state(&a).await), (commit, TaskState::Merged));
    assert!(w.worker.checked.lock().unwrap().is_empty(), "nothing new to check");
}

#[tokio::test]
async fn a_paused_run_lands_nothing() {
    let mut w = World::new(0).await;
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    w.kit.ctx.store.set_run_paused(w.kit.ctx.run_id, true).await.unwrap();
    w.lander.pass(now_ms()).await.unwrap();
    assert_eq!((w.state(&a).await, *w.worker.merges.lock().unwrap()), (TaskState::Gate, 0));
}

/// The pause and the move of main take the same lock, so nothing lands once a pause is written.
#[tokio::test]
async fn a_pause_written_during_the_check_stops_the_landing() {
    let mut w = World::new(0).await;
    let a = w.ended(1, "docs/a.md", "# A\n").await;
    let main = w.main();
    let (control, worker) = (Arc::clone(&w.lander.control), Arc::clone(&w.worker));
    let (store, run) = (w.kit.ctx.store.clone(), w.kit.ctx.run_id);
    let guard = control.lock().await;
    let pause = async {
        while worker.checked.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        store.set_run_paused(run, true).await.unwrap();
        drop(guard);
    };
    let (landed, ()) = tokio::join!(w.lander.pass(now_ms()), pause);
    landed.unwrap();
    assert_eq!((w.main(), w.state(&a).await), (main, TaskState::Gate));

    store.set_run_paused(run, false).await.unwrap();
    w.lander.pass(now_ms()).await.unwrap();
    assert_eq!(w.state(&a).await, TaskState::Merged);
    assert_eq!(w.worker.checked.lock().unwrap().len(), 1, "it was checked already");
    assert!(control.is_direct(&w.main()), "an attempt that loses main to it loses to its own run");
}

#[test]
fn main_moves_only_when_no_gate_attempt_is_built_on_it() {
    let on = |base: Option<&str>| GateWork { base: base.map(str::to_owned), worker: None };
    assert!(may_land(&[], "m2", 0), "the gate is quiet");
    assert!(may_land(&[on(Some("m1")), on(None)], "m2", 0), "one is stale already, one takes the new main");
    assert!(!may_land(&[on(Some("m1")), on(Some("m2"))], "m2", LAND_BY_MS - 1), "its CI would be lost");
    assert!(may_land(&[on(Some("m2"))], "m2", LAND_BY_MS), "but documents do not wait for ever");
}

#[test]
fn only_documents_under_docs_land_without_the_gate() {
    let only = |files: &[&str]| documents_only(&files.iter().map(|f| (*f).to_owned()).collect::<Vec<_>>());
    assert!(only(&["docs/a.md", "docs/research/limits.csv"]));
    for bad in ["README.md", "docs/run.sh", "docs", "docs/a", "src/docs/a.md", "docs/../a.md", "docs/.git/a.md"] {
        assert!(!only(&["docs/a.md", bad]), "{bad}");
    }
    assert!(!only(&[]));
}

#[test]
fn links_programs_large_files_and_keys_are_found() {
    let look = |head: &str, added: &str| {
        let patch = format!(
            "diff --git a/docs/a.md b/docs/a.md\n{head}\n--- a/docs/a.md\n+++ b/docs/a.md\n@@ -7,2 +7,3 @@ x\n same\n-old\n+new\n+{added}\n"
        );
        inspect(&json!({"patch": patch, "truncated": false}))
    };
    assert_eq!(look("new file mode 100644", "Use a token such as sk-your-key-goes-here-please."), Finding::Plain);
    for mode in ["new file mode 120000", "new file mode 160000", "old mode 100644\nnew mode 100755"] {
        assert!(matches!(look(mode, "x"), Finding::Unfit(_)), "{mode}");
    }
    for key in ["key: AKIA0123456789ABCDEF", "`sk-abcdefghij0123456789`", "-----BEGIN OPENSSH PRIVATE KEY-----"] {
        assert_eq!(look("index 1..2 100644", key), Finding::Secret("docs/a.md line 9".into()), "{key}");
    }
    let binary = json!({"patch": "diff --git a/docs/a.txt b/docs/a.txt\nBinary files a/docs/a.txt and b/docs/a.txt differ\n", "truncated": false});
    assert!(matches!(inspect(&binary), Finding::Unfit(_)));
    assert!(matches!(inspect(&json!({"patch": "", "truncated": true})), Finding::Unfit(_)));
    assert!(matches!(inspect(&json!({})), Finding::Unfit(_)));
}
