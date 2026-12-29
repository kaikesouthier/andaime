//! Worlds in which several pieces of work are ready to land together.

use crate::worker::{Hold, worker_cfg};
use crate::world::{World, world_batch};
use andaime_controller::git::MAIN;
use andaime_controller::run::{Check, repo};
use andaime_store::{
    BatchState, BatchTimings, GateBatchEntryRow, GateBatchRow, GateCheck, MainTest, NewGateBatchEntry, TaskState,
    TestCounts,
};
use std::collections::HashSet;

// ---- batches ------------------------------------------------------------------------------

/// Builds a batch row over already-ready member attempts and takes it through the real
/// construction chain (begin_step, bare merges, record_step, checks, ready) in the store.
pub(super) async fn prepare_batch(
    w: &World,
    members: &[(String, i64, i64)],
) -> (GateBatchRow, Vec<GateBatchEntryRow>, String) {
    let base = w.main();
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let entries: Vec<NewGateBatchEntry> = members
        .iter()
        .enumerate()
        .map(|(rank, (task, gate, attempt))| NewGateBatchEntry {
            gate_id: *gate,
            attempt_id: *attempt,
            task_id: task.clone(),
            rank: u32::try_from(rank).unwrap(),
        })
        .collect();
    let ulid = repo::new_ulid();
    let batch = w
        .ctx
        .store
        .create_gate_batch(w.run_id, &base, &plan_fp, "w-01", "gate-batches/demo/", &ulid, &entries)
        .await
        .unwrap()
        .expect("batch");
    let sorted = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    let mut prev_branch = String::new();
    let mut prev_commit = base.clone();
    for (i, entry) in sorted.iter().enumerate() {
        let step_branch = repo::batch_step_branch(batch.id, i);
        assert!(w.ctx.store.gate_batch_begin_step(batch.id, u32::try_from(i).unwrap(), &step_branch).await.unwrap());
        let task = w.ctx.store.task(&entry.task_id).await.unwrap().unwrap();
        let branch = repo::task_branch(&task);
        let into = if i == 0 { MAIN } else { prev_branch.as_str() };
        let (_, commit) = w.bare.merge_into(&branch, into, &step_branch);
        let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
        assert!(
            w.ctx
                .store
                .gate_batch_record_step(batch.id, u32::try_from(i).unwrap(), &commit, &step_branch, &tree, "w-01")
                .await
                .unwrap()
        );
        prev_branch = step_branch;
        prev_commit = commit;
    }
    let tree = w.bare.rev(&format!("{prev_commit}^{{tree}}"));
    let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
    assert!(w.ctx.store.gate_batch_begin_checks(batch.id, &checks).await.unwrap());
    let sample = TestCounts { passed: 5, failed: 0 };
    let verdict = MainTest {
        commit: prev_commit.clone(),
        passed: true,
        tests: Some(sample),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    assert!(
        w.ctx
            .store
            .gate_batch_ready(batch.id, &checks, &tree, Some(sample), Some(&verdict), &BatchTimings::default())
            .await
            .unwrap()
    );
    let batch_row = w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap();
    (batch_row, sorted, prev_commit)
}

pub(super) static BATCH_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) fn build_check() -> GateCheck {
    GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }
}

pub(super) fn lint_and_build() -> Vec<Check> {
    let check = |name: &str, command: &str, timeout_secs| Check {
        name: name.into(),
        command: command.into(),
        timeout_secs,
        ..Check::default()
    };
    vec![check("lint", "cargo clippy", 60), check("build", "cargo build", 600)]
}

/// A world with five tasks that passed by themselves on an older main, for batches of `size`.
pub(super) async fn five_in_line(parallelism: u32, size: u32) -> (World, Vec<String>, Vec<i64>) {
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(parallelism, size, vec![build], None, workers).await;
    let (tasks, gates) = all_ready(&w, &["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]).await;
    (w, tasks, gates)
}

/// Those that fit are the members of the first batch, and each merge ran once, under an id of its own.
pub(super) async fn landed_in_one_go(w: &World, members: &[&String]) {
    let first = &w.batches_of().await[0];
    assert_eq!((first.0, first.1.iter().collect::<Vec<_>>()), (BatchState::Merged, members.to_vec()));
    let id = w.batches().await[0].id;
    let ran = w.fake.ran();
    let merges: Vec<&str> =
        ran.iter().map(|c| c.id.as_str()).filter(|c| c.starts_with(&format!("batch.{id}.merge"))).collect();
    let once: HashSet<&str> = merges.iter().copied().collect();
    let tried = members.len() + w.batches().await[0].binding.left_out.len();
    assert_eq!((merges.len(), once.len()), (tried, tried), "{merges:?}");
    assert_eq!(w.runs_in(id, "cargo build"), 1);
}

/// A world with four tasks that passed by themselves on an older main, for batches of `size`.
pub(super) async fn world_of_four(size: u32) -> (World, [String; 4], [i64; 4]) {
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, size, vec![build], None, workers).await;
    let (tasks, gates) = four_ready(&w).await;
    (w, tasks, gates)
}

pub(super) async fn four_ready(w: &World) -> ([String; 4], [i64; 4]) {
    let (tasks, gates) = all_ready(w, &["a.txt", "b.txt", "c.txt", "d.txt"]).await;
    (tasks.try_into().unwrap(), gates.try_into().unwrap())
}

/// A task for each of `files` that passed by itself on an older main.
pub(super) async fn all_ready(w: &World, files: &[&str]) -> (Vec<String>, Vec<i64>) {
    let (mut tasks, mut gates) = (Vec::new(), Vec::new());
    for file in files {
        let (task, _, gate) = w.add_task(file, &[file], file, "x\n", "").await;
        tasks.push(task);
        gates.push(gate);
    }
    let ready: Vec<(&str, i64)> = tasks.iter().map(String::as_str).zip(gates.iter().copied()).collect();
    w.ready_on_an_older_main(&ready).await;
    (tasks, gates)
}

/// The same with a check that takes long, and with a fifth task whose own check hangs: the gate has more
/// work to come. Its hold is the last value.
pub(super) async fn world_of_five(size: u32) -> (World, [String; 4], [i64; 4], (String, Hold)) {
    let workers = (1..=5).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(6, size, lint_and_build(), None, workers).await;
    let (tasks, gates) = four_ready(&w).await;
    let hold = w.fake.set_hold("test e", 0);
    let (last, ..) = w.add_task("e", &["e.txt"], "e.txt", "e\n", "test e").await;
    (w, tasks, gates, (last, hold))
}

pub(super) async fn all_merged(w: &World, tasks: &[String]) -> bool {
    for task in tasks {
        if w.task_state(task).await != TaskState::Merged {
            return false;
        }
    }
    true
}
