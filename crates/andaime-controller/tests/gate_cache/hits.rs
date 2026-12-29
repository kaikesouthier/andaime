//! A check that passed on the same files, by the same tools, is not run again, and nothing else is spared.

use crate::worker::{PROBE, shell_ok};
use crate::world::{WorldOpts, check, expected_env, finish_args, world};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{Gate, GateExec, Step};
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::tools::FinishTool;
use andaime_controller::run::{CacheMode, Caller, Check, ControllerTool, RunCtx, repo};
use andaime_core::ToolOutput;
use andaime_store::{CheckKey, EnvIdentity, GATE_CACHE_SCHEMA, PreflightState, TaskState, TestCounts};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

// ---- tests ----------------------------------------------------------------------------------------

#[tokio::test]
async fn cache_hit_runs_no_shell_check_and_marks_the_check_cached() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], Some("pytest -q"), "cargo test")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    let env = expected_env("boot-a", &probe_out);
    let tree = w.task_tree();
    let base = w.main.clone();
    w.seed(
        "check:build",
        "cargo build",
        600,
        &tree,
        &base,
        &env,
        Some(TestCounts { passed: 5, failed: 0 }),
        "5 passed, 0 failed",
    )
    .await;
    w.seed(
        "done-test",
        "cargo test",
        1800,
        &tree,
        &base,
        &env,
        Some(TestCounts { passed: 7, failed: 0 }),
        "7 passed, 0 failed",
    )
    .await;
    w.seed("project-test", "pytest -q", 1800, &tree, &base, &env, Some(TestCounts { passed: 9, failed: 0 }), "").await;

    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let ran = w.fake.procs();
    for command in ["cargo build", "cargo test", "pytest -q"] {
        assert!(w.fake.shell_ids(command).is_empty(), "cached `{command}` ran no shell: {ran:?}");
    }
    let probe_call =
        ran.iter().find(|c| c.tool == "shell" && c.input["command"] == PROBE).expect("the cache probe ran");
    assert!(probe_call.id.contains(".probe-"), "{}", probe_call.id);
    let pos = |needle: &str| ran.iter().position(|c| c.id.contains(needle)).unwrap_or(usize::MAX);
    assert!(
        pos(".merge") < pos(".verify.e") && pos(".verify.e") < pos(".probe-") && pos(".probe-") < pos(".diff"),
        "{:?}",
        ran.iter().map(|c| &c.id).collect::<Vec<_>>()
    );

    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let by_name = |name: &str| row.checks.iter().find(|c| c.name == name).cloned().unwrap_or_default();
    let build = by_name("build");
    assert_eq!((build.state.as_str(), build.cached, build.detail.as_str()), ("pass", true, "5 passed, 0 failed"));
    let done = by_name("done-test");
    assert_eq!((done.state.as_str(), done.cached, done.detail.as_str()), ("pass", true, "7 passed, 0 failed"));
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
    assert_eq!(
        task.data.tests,
        Some(TestCounts { passed: 7, failed: 0 }),
        "the cached done-test counts reach TaskData"
    );
    let verdict = w.store.main_test(w.ctx.run_id).await.unwrap().expect("main verdict");
    assert_eq!((verdict.passed, verdict.tests), (true, Some(TestCounts { passed: 9, failed: 0 })));
    assert_eq!(verdict.env, env.digest(), "the project done-test hit records the full environment digest");
    assert_eq!(w.store.test_samples(w.ctx.run_id).await.unwrap().last().map(|s| s.passing), Some(9));
}

#[tokio::test]
async fn preflight_passes_then_finish_enqueues_gate_and_cache_hits_when_merge_tree_and_base_match() {
    let mut opts = WorldOpts::gate(
        vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            pre_gate: true,
            ..Check::default()
        }],
        None,
        "",
    );
    opts.gate.pre_gate = true;
    opts.in_gate = false;
    let w = world(opts).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let env = expected_env("boot-a", &probe_out);

    let caller = Caller {
        agent: "builder-01".into(),
        session: 1,
        role: andaime_agent::Role::Builder,
        task: Some(w.task.clone()),
    };
    let tool = FinishTool::new(Arc::clone(&w.fake) as Arc<dyn WorkerLink>);
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.60", &finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    assert_eq!(task.data.preflight.unwrap().state, PreflightState::Passed);
    let key = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env);
    assert!(w.store.gate_cache_get(&key.key()).await.unwrap().is_some(), "preflight wrote the verified cache entry");
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1);

    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(
        w.fake.shell_ids("cargo build").len(),
        1,
        "the gate hit the preflight entry and ran no check shell: {:?}",
        w.fake.procs().iter().map(|c| &c.id).collect::<Vec<_>>()
    );
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let build = row.checks.iter().find(|c| c.name == "build").cloned().unwrap();
    assert_eq!((build.state.as_str(), build.cached), ("pass", true));
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged);
}

#[tokio::test]
async fn main_advancing_after_preflight_forces_gate_rerun() {
    let mut opts = WorldOpts::gate(
        vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            pre_gate: true,
            ..Check::default()
        }],
        None,
        "",
    );
    opts.gate.pre_gate = true;
    opts.in_gate = false;
    let w = world(opts).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let caller = Caller {
        agent: "builder-01".into(),
        session: 1,
        role: andaime_agent::Role::Builder,
        task: Some(w.task.clone()),
    };
    let r = FinishTool::new(Arc::clone(&w.fake) as Arc<dyn WorkerLink>)
        .call(&w.ctx, &caller, "builder-01.1.1.61", &finish_args())
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1, "preflight ran the check once");

    // Another commit moves main (same and then different tree): the merge base changes, so the
    // preflight entry's base OID can never match the gate's key.
    let new_main = w.bare.commit_file(MAIN, &w.main, "other.py", "print('main moved')\n");
    assert_ne!(new_main, w.main);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 2, "the gate re-ran the check on the new base");
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let build = row.checks.iter().find(|c| c.name == "build").cloned().unwrap();
    assert_eq!((build.state.as_str(), build.cached), ("pass", false), "a moved main is a cache miss");
}

#[tokio::test]
async fn failed_timeout_and_skipped_results_are_not_cached() {
    let cases: [(&str, ToolOutput, Step); 3] = [
        ("failed", shell_ok("error: failed\n[exit code: 1]", 1), Step::Done),
        ("timed_out", ToolOutput::ok("timed out").with_metadata(json!({"timed_out": true})), Step::Done),
        ("broken", ToolOutput::ok("no exit code"), Step::Wait(String::new())),
    ];
    for (label, out, want) in cases {
        let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
        let probe_out = shell_ok("toolchain A", 0);
        w.fake.set_probe(probe_out.clone());
        // Fail only the merged attempt checkout so the baseline on main passes and the failure
        // stays attributed to the task (the non-pass must still never be cached).
        w.fake.set_attempt_command("cargo build", out);
        // What ran out of its time runs once more, and here that is no better.
        w.fake.fails_twice.store(true, Ordering::SeqCst);
        let mut gate = w.gate();
        let step = gate.step().await.unwrap();
        if let Step::Wait(_) = want {
            assert!(matches!(step, Step::Wait(_)), "{label}: {step:?}");
        } else {
            assert_eq!(step, want, "{label}");
        }
        let env = expected_env("boot-a", &probe_out);
        let key = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env);
        assert!(
            w.store.gate_cache_get(&key.key()).await.unwrap().is_none(),
            "{label}: a non-pass check is never cached"
        );
        if label != "broken" {
            let runs = if label == "timed_out" { 3 } else { 2 };
            assert_eq!(w.fake.shell_ids("cargo build").len(), runs, "{label}: the merged check and its baseline ran");
        }
    }

    // A check that opted out of the cache runs but is never stored.
    let mut opts = WorldOpts::gate(
        vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            cache: Some(CacheMode::Off),
            ..Check::default()
        }],
        None,
        "",
    );
    opts.gate.cache = CacheMode::Run;
    let w = world(opts).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1);
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0, "an opted-out check is never cached");
}

#[tokio::test]
async fn toolchain_probe_change_or_failure_invalidates_cache() {
    // Same worker boot, same attempt: a changed probe output changes the env tag and cache key,
    // so the check re-runs and a second entry is stored under the new environment.
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "cargo test")).await;
    let probe_a = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_a.clone());
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    *w.fake.stop_on_command.lock().unwrap() = Some(("cargo build".into(), w.ctx.shutdown.clone()));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Stopped, "stopped after the first check ran and cached");
    let probe_ids_a = w.fake.shell_ids(PROBE);
    let check_ids_a = w.fake.shell_ids("cargo build");
    assert_eq!((probe_ids_a.len(), check_ids_a.len()), (1, 1), "{probe_ids_a:?} {check_ids_a:?}");
    let env_a = expected_env("boot-a", &probe_a);
    let key_a = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env_a);
    assert!(w.store.gate_cache_get(&key_a.key()).await.unwrap().is_some(), "probe A entry exists");

    let probe_b = shell_ok("toolchain B", 0);
    w.fake.set_probe(probe_b.clone());
    let ctx = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let probe_ids = w.fake.shell_ids(PROBE);
    let check_ids = w.fake.shell_ids("cargo build");
    assert_eq!(probe_ids.len(), 2, "the probe ran again after the restart: {probe_ids:?}");
    assert_ne!(probe_ids[0], probe_ids[1], "each probe run has a fresh id");
    assert_eq!(check_ids.len(), 2, "a toolchain change re-ran the check: {check_ids:?}");
    assert_ne!(check_ids[0], check_ids[1], "the check exec id carries the new toolchain tag");
    let env_b = expected_env("boot-a", &probe_b);
    let key_b = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env_b);
    assert!(w.store.gate_cache_get(&key_b.key()).await.unwrap().is_some(), "probe B entry exists");
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged);

    // A failed probe disables the cache: checks run with the base (non-probe) env tag and nothing
    // is cached.
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("probe failed", 1));
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.shell_ids(PROBE).len(), 1, "the probe ran once");
    let base_env = EnvIdentity {
        project: "demo".into(),
        worker_id: "w-01".into(),
        boot_id: "boot-a".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: String::new(),
    };
    let expected =
        format!("gate.T-001.{}.0.check0-{}.e{}", w.gate_id, repo::fingerprint("cargo build"), base_env.tag());
    assert_eq!(w.fake.shell_ids("cargo build"), [expected], "a failed probe leaves the base env tag");
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0, "nothing cached with a failed probe");
}

#[test]
fn cache_hit_requires_every_key_component() {
    let env = EnvIdentity {
        project: "demo".into(),
        worker_id: "w-01".into(),
        boot_id: "boot-a".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: "fedcba9876543210".into(),
    };
    let base = CheckKey {
        schema: GATE_CACHE_SCHEMA,
        run_id: 1,
        project: "demo".into(),
        slot: "check:build".into(),
        tree_oid: "t".repeat(40),
        base_oid: "b".repeat(40),
        command: "cargo build".into(),
        timeout_secs: 600,
        env,
    };
    let key = base.key();
    for mutate in [
        (|c: &mut CheckKey| c.schema += 1) as fn(&mut CheckKey),
        |c: &mut CheckKey| c.run_id += 1,
        |c: &mut CheckKey| c.project.push('x'),
        |c: &mut CheckKey| c.slot.push('x'),
        |c: &mut CheckKey| c.tree_oid.push('x'),
        |c: &mut CheckKey| c.base_oid.push('x'),
        |c: &mut CheckKey| c.command.push('x'),
        |c: &mut CheckKey| c.timeout_secs += 1,
        |c: &mut CheckKey| c.env.project.push('x'),
        |c: &mut CheckKey| c.env.worker_id.push('x'),
        |c: &mut CheckKey| c.env.boot_id.push('x'),
        |c: &mut CheckKey| c.env.os.push('x'),
        |c: &mut CheckKey| c.env.arch.push('x'),
        |c: &mut CheckKey| c.env.shell_env_digest.push('x'),
        |c: &mut CheckKey| c.env.toolchain_digest.push('x'),
    ] {
        let mut changed = base.clone();
        mutate(&mut changed);
        assert_ne!(changed.key(), key, "a changed component must miss");
    }
}

#[tokio::test]
async fn legacy_worker_without_boot_id_never_caches() {
    let mut opts = WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "");
    opts.worker = None;
    let w = world(opts).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids(PROBE).is_empty(), "no probe on a legacy worker");
    let expected = format!("gate.T-001.{}.0.check0-{}", w.gate_id, repo::fingerprint("cargo build"));
    assert_eq!(w.fake.shell_ids("cargo build"), [expected], "legacy exec ids stay unchanged");
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0, "a legacy worker never caches");

    // Cache off on a new worker: no probe, no cache writes, env-tagged ids stay.
    let mut opts = WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "");
    opts.gate.cache = CacheMode::Off;
    opts.gate.toolchain_probe = None;
    let w = world(opts).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids(PROBE).is_empty(), "cache off runs no probe");
    let id = w.fake.shell_ids("cargo build").remove(0);
    assert!(id.starts_with(&format!("gate.T-001.{}.0.check0-", w.gate_id)) && id.contains(".e"), "{id}");
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0);
}

#[tokio::test]
async fn preflight_result_is_reused_across_a_main_move_with_the_same_merged_tree() {
    let mut opts = WorldOpts::gate(
        vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            pre_gate: true,
            ..Check::default()
        }],
        None,
        "",
    );
    opts.gate.pre_gate = true;
    opts.in_gate = false;
    let w = world(opts).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let caller = Caller {
        agent: "builder-01".into(),
        session: 1,
        role: andaime_agent::Role::Builder,
        task: Some(w.task.clone()),
    };
    let r = FinishTool::new(Arc::clone(&w.fake) as Arc<dyn WorkerLink>)
        .call(&w.ctx, &caller, "builder-01.1.1.62", &finish_args())
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1, "preflight ran the check once");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.data.preflight.as_ref().map(|p| p.state), Some(PreflightState::Passed));

    // Main moves by an empty commit (same tree): the merged tree still equals the tree preflight
    // verified, so the preflight cache entry is reused even though the base commit changed.
    let old_main = w.main();
    let tree = w.bare.rev(&format!("{old_main}^{{tree}}"));
    let new_main = w.bare.git(&["commit-tree", &tree, "-p", &old_main, "-m", "empty main move"]);
    w.bare.git(&["update-ref", "refs/heads/main", &new_main]);
    assert_ne!(new_main, old_main);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(
        w.fake.shell_ids("cargo build").len(),
        1,
        "the preflight entry was reused for the identical merged tree across the main move"
    );
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let build = row.checks.iter().find(|c| c.name == "build").unwrap();
    assert_eq!((build.state.as_str(), build.cached), ("pass", true));
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged);
}

/// A done-test is the same with blanks around it: the preflight of a `finish` and the gate after it run it, and
/// remember its pass, by the same words.
#[tokio::test]
async fn a_done_test_with_blanks_around_it_runs_once_for_the_preflight_and_the_gate() {
    let mut opts = WorldOpts::gate(Vec::new(), None, "  cargo test -p app\n");
    opts.gate.pre_gate = true;
    opts.gate.pre_gate_done_test = true;
    opts.in_gate = false;
    let w = world(opts).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let ran = || {
        let commands = w.fake.procs().into_iter().filter_map(|c| c.input["command"].as_str().map(str::to_owned));
        commands.filter(|command| command.trim() == "cargo test -p app").collect::<Vec<_>>()
    };

    let caller = Caller {
        agent: "builder-01".into(),
        session: 1,
        role: andaime_agent::Role::Builder,
        task: Some(w.task.clone()),
    };
    let tool = FinishTool::new(Arc::clone(&w.fake) as Arc<dyn WorkerLink>);
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.61", &finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(ran().len(), 1, "the preflight ran it: {:?}", ran());

    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(ran(), ["cargo test -p app"], "the gate took the pass that the preflight saw");
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let done = row.checks.iter().find(|c| c.name == "done-test").cloned().unwrap();
    assert_eq!((done.state.as_str(), done.cached), ("pass", true));
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged);
}
