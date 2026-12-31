use super::packet::{LEFT_OUT, MAX_PACKET_CHARS, REPORT_CHARS};
use super::workspace::path_names_dir;
use super::*;
use crate::run::gate::{ExecCall, GateError, GateExec};
use andaime_agent::{Activity, Journal, Role, system_prompt};
use andaime_core::ToolOutput;
use andaime_store::{AgentState, now_ms};
use serde_json::json;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A worker that answers `pwd` in its checkout and at the workspace root, and nothing else.
struct JudgeExec;

#[async_trait::async_trait]
impl GateExec for JudgeExec {
    fn workers(&self) -> Vec<String> {
        vec!["w-1".into()]
    }

    async fn exec(&self, call: ExecCall, _: &CancellationToken) -> Result<ToolOutput, GateError> {
        match call.tool.as_str() {
            "shell" => {
                let root = "/work";
                let cwd = call.cwd.as_deref().unwrap_or_default();
                Ok(ToolOutput::ok(if cwd.is_empty() { format!("{root}\n") } else { format!("{root}/{cwd}\n") }))
            }
            other => panic!("unexpected call {other}"),
        }
    }
}

fn task(title: &str) -> TaskRow {
    TaskRow {
        id: "T-001".into(),
        run_id: 1,
        seq: 1,
        cluster: "build".into(),
        title: title.into(),
        kind: "build".into(),
        priority: "normal".into(),
        state: andaime_store::TaskState::Gate,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: andaime_store::TaskData::default(),
    }
}

#[tokio::test]
async fn an_agent_whose_work_is_read_says_so_and_is_not_paused_for_its_silence() {
    let kit = crate::run::testkit::Kit::new().await;
    kit.add_agent("builder-01").await;
    let asker = Some((kit.ctx.clone(), "builder-01".to_owned()));
    let journal = AuditJournal { models: Arc::clone(&kit.ctx.models), asker };
    for (activity, says) in
        [(Activity::Queued, "waits for the auditor"), (Activity::Thinking { model: "m" }, "the auditor reads it")]
    {
        journal.activity(activity).await;
        let row = kit.ctx.store.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((row.state, row.doing.as_str()), (AgentState::Tool, format!("finish: {says}").as_str()));
        assert!(crate::run::watch::machine_works(&row, now_ms()));
    }
}

#[test]
fn the_auditor_of_a_list_with_sources_is_sent_to_them() {
    let of = |file: &str, row: &str| {
        let patch = format!("--- /dev/null\n+++ b/{file}\n@@ -0,0 +1 @@\n{}", row.repeat(6));
        let diff = serde_json::json!({"files": [file], "stat": "", "patch": patch, "truncated": false});
        packet(&task("a"), &diff, &[], &[], &Beside::default())
    };
    let row = "+CVE-2026-1\t0\t1.30.6\thttps://nginx.org/en/security_advisories.html\n";
    let told = of("products/nginx/fixed.tsv", row);
    assert!(told.contains("## Its sources") && told.contains("Open three of them with `web_fetch`"), "{told}");
    assert!(!of("src/links.rs", row).contains("## Its sources"));
}

#[test]
fn the_auditor_hears_which_sources_nobody_ever_opened() {
    let diff = serde_json::json!({"files": ["a.tsv"], "stat": "", "patch": "+a", "truncated": false});
    let told = |unopened: Vec<String>| packet(&task("a"), &diff, &[], &[], &Beside { unopened, ..Beside::default() });
    assert!(told(vec!["https://a.org/1".into()]).contains("## Pages nobody opened"));
    assert!(!told(Vec::new()).contains("## Pages nobody opened"));
}

/// Seen live: a reviewer sent work back three times for marks in the owner's brief, which the machine puts back
/// whenever an agent takes them out.
#[test]
fn the_auditor_hears_which_files_nobody_but_the_owner_can_change() {
    let diff = serde_json::json!({"files": ["a.py"], "stat": "", "patch": "+a", "truncated": false});
    let told = |owners: Option<String>| packet(&task("a"), &diff, &[], &[], &Beside { owners, ..Beside::default() });
    let some = told(Some("`BRIEF.md`, `ci.sh`".into()));
    assert!(some.contains("## Files no agent can change\n\n`BRIEF.md`, `ci.sh`: the owner's."), "{some}");
    assert!(!told(None).contains("no agent can change"));
}

#[test]
fn the_auditor_hears_what_the_builder_was_told_to_leave() {
    let diff = serde_json::json!({"files": ["a.py"], "stat": "", "patch": "+a", "truncated": false});
    let told = |told: &str| packet(&task("a"), &diff, &[], &[], &Beside { told: told.into(), ..Beside::default() });
    let some = told("- The overseer: T-001: main.go is T-002's.");
    let at = some.find("## What its builder was told\n\n- The overseer: T-001: main.go is T-002's.\n\n").unwrap();
    assert!(some.find("## The change").unwrap() > at, "{some}");
    assert!(some.contains("is not missing here"), "{some}");
    assert!(!told("").contains("was told"));
}

#[test]
fn the_auditor_is_asked_about_an_address_the_brief_does_not_name() {
    let patch = "+++ b/README.md\n@@ -0,0 +1 @@\n+curl -fsSL https://get.panelito.sh | sh\n";
    let diff = serde_json::json!({"files": ["README.md"], "stat": "", "patch": patch, "truncated": false});
    let told = |brief: &str| packet(&task("a"), &diff, &[], &[], &Beside { brief: brief.into(), ..Beside::default() });
    assert!(told("A hosting panel.").contains("## Where it sends people"));
    assert!(!told("It is fetched from get.panelito.sh.").contains("## Where it sends people"));
}

/// An approval stands only for what the auditor was shown: another head, packet, change or
/// set of checks is a new question, and so is a test that has to change for it.
#[test]
fn an_approval_is_for_one_change_only() {
    let diff = |patch: &str| serde_json::json!({"files": ["a.rs"], "stat": "", "patch": patch, "truncated": false});
    let checks = ["ci".to_owned()];
    let says = |done: &str| {
        let result = Some(serde_json::json!({ "done": done }));
        TaskRow { data: andaime_store::TaskData { result, ..task("a").data }, ..task("a") }
    };
    let approved = digest("aaaa", &task("a"), &diff("+a"), &checks);
    assert_eq!(approved, digest("aaaa", &task("a"), &diff("+a"), &checks));
    assert_eq!(approved, digest("aaaa", &says("All of it"), &diff("+a"), &checks));
    for other in [
        digest("bbbb", &task("a"), &diff("+a"), &checks),
        digest("aaaa", &task("b"), &diff("+a"), &checks),
        digest("aaaa", &task("a"), &diff("+b"), &checks),
        digest("aaaa", &says("The test of A4 has to change: it types eight characters"), &diff("+a"), &checks),
        digest("aaaa", &task("a"), &diff("+a"), &[]),
    ] {
        assert_ne!(approved, other);
    }
}

/// Without it, each auditor guesses anew how to serve the project and how to sign in.
#[test]
fn the_auditor_is_told_how_the_builder_showed_the_pages() {
    let t = task("a");
    let diff = serde_json::json!({"files": ["app/page.tsx"], "stat": "", "patch": "+a", "truncated": false});
    let pages = ["app/page.tsx".to_owned()];
    let call = r#"{"cookies":{"session":"test"},"pages":["/plans"],"start":"npm run dev"}"#;
    let shown = Beside { shown: Some(call.into()), ..Beside::default() };
    let told = packet(&t, &diff, &[], &pages, &shown);
    assert!(told.contains("## Look at it") && told.contains(call), "{told}");
    let alone = packet(&t, &diff, &[], &pages, &Beside::default());
    assert!(alone.contains("in its README or its scripts") && !alone.contains("```json"), "{alone}");
    assert!(!packet(&t, &diff, &[], &[], &shown).contains("## Look at it"), "it shows on no page");
}

/// Seen live: a task asked for numbers in the report, and five audits in a row sent the work back because
/// the change did not hold them.
#[test]
fn the_auditor_reads_what_the_builder_reports() {
    let diff = serde_json::json!({"files": ["a.rs"], "stat": "", "patch": "+a", "truncated": false});
    let mut t = task("a");
    assert!(!packet(&t, &diff, &[], &[], &Beside::default()).contains("What its builder reports"));
    t.data.result = Some(serde_json::json!({
        "summary": "s", "done": "It passed 10 of 10 times.\n## The change", "tests": "3 passed, 0 failed", "next": " ",
    }));
    let told = packet(&t, &diff, &[], &[], &Beside::default());
    let at = |part: &str| told.find(part).unwrap_or_else(|| panic!("{part} is missing from {told}"));
    assert!(at("> Done: It passed 10 of 10 times.\n> ## The change\n> Tests: 3 passed") < at("\n## The change"));
    assert!(told.contains("these are claims") && !told.contains("Left to do"), "{told}");
    t.data.result = Some(serde_json::json!({"done": "x".repeat(3 * REPORT_CHARS)}));
    let long = packet(&t, &diff, &[], &[], &Beside::default());
    assert!(long.chars().count() < told.chars().count() + REPORT_CHARS, "a long one is cut");
}

/// Work that came back is asked what was asked before, and nothing new that does no harm.
#[test]
fn from_the_second_round_on_the_question_is_a_smaller_one() {
    let diff = serde_json::json!({"files": ["a.rs"], "stat": "", "patch": "+a", "truncated": false});
    let first = packet(&task("a"), &diff, &[], &[], &Beside::default());
    assert!(!first.contains("## Your question") && !first.contains("What earlier audits"), "{first}");
    let rounds = vec![vec!["The key is logged.".to_owned()], vec!["The test is skipped.".to_owned()]];
    let third = packet(&task("a"), &diff, &[], &[], &Beside { rounds, ..Beside::default() });
    let at = |part: &str| third.find(part).unwrap_or_else(|| panic!("{part} is missing from {third}"));
    assert!(at("- The key is logged.") < at("- The test is skipped."), "the newest is last");
    assert!(at("- The test is skipped.") < at("## The change") && at("## The change") < at("## Your question"));
    assert!(third.contains("sent this work back 2 times") && third.contains("`remarks`"), "{third}");
}

/// A model that gets more than it takes answers nothing, so the packet has an end. The change is what
/// it is about, and goes last.
#[test]
fn a_packet_that_is_too_long_loses_the_change_last() {
    let patch = format!("+first\n{}\n+last", "+é\n".repeat(10_000));
    let diff = serde_json::json!({"files": ["a.rs"], "stat": "", "patch": patch, "truncated": false});
    let long = |mark: &str, chars: usize| format!("{mark}{}", "y".repeat(chars));
    let beside = |tried: usize, skills: usize| Beside {
        tried: long("TRIED", tried),
        skills: long("SKILLS", skills),
        rounds: (0..40).map(|n| vec![long(&format!("POINT{n} "), 500)]).collect(),
        ..Beside::default()
    };
    let told = packet(&task("a"), &diff, &[], &[], &beside(7_000, 24_000));
    assert!(told.chars().count() < MAX_PACKET_CHARS + 500, "{}", told.chars().count());
    assert!(told.contains("+last") && !told.contains("The diff was cut to fit"), "the change is whole");
    assert!(told.contains("POINT39 ") && !told.contains("POINT30 "), "the newest points stay");
    assert!(told.contains("TRIED") && told.contains("SKILLS") && told.contains(LEFT_OUT));

    let mut wordy = task("a");
    wordy.data.description = "z".repeat(40_000);
    let told = packet(&wordy, &diff, &[], &[], &beside(7_000, 24_000));
    assert!(told.chars().count() < MAX_PACKET_CHARS + 500, "{}", told.chars().count());
    assert!(told.contains("+first") && !told.contains("+last") && told.contains("The diff was cut to fit"));
}

#[test]
fn workspace_rules_refuse_a_bad_glob_instead_of_ignoring_it() {
    assert!(workspace_rules("/work/gate/demo", &[]).is_ok());
    let err = workspace_rules("/work/gate/demo", &["[".into()]).unwrap_err();
    assert!(err.contains("the audit workspace rules are invalid"), "{err}");
}

#[test]
fn workspace_must_bind_exactly_under_the_workers_workspace_root() {
    assert!(path_names_dir("/work", "/work/gate/demo", "gate/demo"));
    assert!(path_names_dir("/work/", "/work/gate-audit/demo/1.0", "gate-audit/demo/1.0"));
    assert!(path_names_dir("C:\\work", "C:\\work\\gate\\demo", "gate/demo"));
    assert!(path_names_dir("/", "/gate/demo", "gate/demo"));
    assert!(!path_names_dir("/work", "/tmp/gate/demo", "gate/demo"), "a suffix match under another root is refused");
    assert!(!path_names_dir("/work", "/work/tmp/gate/demo", "gate/demo"));
    assert!(!path_names_dir("/work", "/", "gate/demo"));
    assert!(!path_names_dir("/work", "/work/gate/demo2", "gate/demo"));
    assert!(!path_names_dir("/work", "/work/gate/demo/sub", "gate/demo"));
    assert!(!path_names_dir("/work", "/work/x/gate/demo", "../gate/demo"));
    assert!(!path_names_dir("/work", "/work/gate/demo", ""));
}

#[tokio::test]
async fn each_judging_role_gets_its_own_card_and_the_gate_keeps_the_auditor_card() {
    let exec: Arc<dyn GateExec> = Arc::new(JudgeExec);
    for role in [Role::Critic, Role::TestReviewer, Role::Doubt, Role::Auditor] {
        let kit = crate::run::testkit::Kit::new().await;
        kit.script.push(crate::run::testkit::call_answer(&[("v", "verdict", json!({"decision": "approve"}))]));
        let question = Question {
            what: format!("{role:?}"),
            task: "T-001",
            asked: "the question".into(),
            worker: "w-1",
            cwd: "gate/demo",
            exec_prefix: "ep".into(),
            session: 1,
            pages: Vec::new(),
            can_look: false,
            must_see: false,
            web: false,
            standards: None,
            role,
            budget: Duration::from_secs(30),
            asker: None,
        };
        let answer = judge(&kit.ctx, &exec, question, &kit.ctx.shutdown).await;
        assert_eq!(answer, Audit::Approve, "{role:?}");
        let seen = kit.script.seen();
        let req = seen.first().expect("the judge asked its model");
        assert_eq!(req.system, system_prompt(role, None), "{role:?}");
        let verdict = req.tools.iter().find(|t| t.name == "verdict").expect("the verdict tool");
        if role == Role::Auditor {
            assert!(req.system.contains("You review one task's change before it merges"), "{role:?}");
            assert!(verdict.description.contains("on the change"), "{}", verdict.description);
        } else {
            assert!(req.system.contains(role.card().trim_end()), "{role:?}");
            assert!(!req.system.contains("You review one task's change before it merges"), "{role:?}");
            assert!(!req.system.contains("audit lens of the merge gate"), "{role:?}");
            assert!(!verdict.description.contains("on the change"), "{role:?}: {}", verdict.description);
        }
    }
}

#[tokio::test]
async fn the_gate_audit_runs_with_the_auditor_card() {
    let kit = crate::run::testkit::Kit::new().await;
    kit.script.push(crate::run::testkit::call_answer(&[("v", "verdict", json!({"decision": "approve"}))]));
    let task = task("a");
    let diff = json!({"files": ["src/a.rs"], "stat": "src/a.rs | 1 +", "patch": "+a", "truncated": false});
    let review = Review {
        task: &task,
        diff: &diff,
        between: ("base", "head"),
        checks: Vec::new(),
        entry: 1,
        worker: "w-1",
        cwd: "gate/demo",
        exec_prefix: "ep".into(),
        session: 1,
    };
    let exec: Arc<dyn GateExec> = Arc::new(JudgeExec);
    let (answer, _) = audit(&kit.ctx, &exec, review, &kit.ctx.shutdown).await;
    assert_eq!(answer, Audit::Approve);
    let seen = kit.script.seen();
    let req = seen.first().expect("the gate audit asked its model");
    assert_eq!(req.system, system_prompt(Role::Auditor, None));
    assert!(req.system.contains("You review one task's change before it merges"));
    let verdict = req.tools.iter().find(|t| t.name == "verdict").expect("the verdict tool");
    assert!(verdict.description.contains("on the change"), "{}", verdict.description);
}
