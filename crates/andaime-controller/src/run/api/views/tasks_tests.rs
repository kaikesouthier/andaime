use super::*;
use andaime_store::TaskData;

fn task(id: &str, state: TaskState, deps: &[&str]) -> andaime_store::TaskRow {
    andaime_store::TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 0,
        cluster: "store".into(),
        title: id.into(),
        kind: "build".into(),
        priority: "normal".into(),
        state,
        owner: None,
        updated_at: 0,
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData::default(),
    }
}

#[test]
fn unblocks_counts_open_dependents_directly_or_not() {
    let tasks = [
        task("T-001", TaskState::Merged, &[]),
        task("T-002", TaskState::Running, &["T-001"]),
        task("T-003", TaskState::Waiting, &["T-002"]),
        task("T-004", TaskState::Waiting, &["T-002", "T-003"]),
        task("T-005", TaskState::Merged, &["T-001"]),
    ];
    let n = unblocks(&tasks);
    assert_eq!((n["T-001"], n["T-002"], n["T-003"], n["T-004"]), (3, 2, 1, 0));
}

#[test]
fn unblocks_counts_a_task_reached_twice_once_and_leaves_out_replaced_ones() {
    let tasks = [
        task("T-001", TaskState::Ready, &[]),
        task("T-002", TaskState::Waiting, &["T-001"]),
        task("T-003", TaskState::Waiting, &["T-001"]),
        task("T-004", TaskState::Waiting, &["T-002", "T-003"]),
        task("T-005", TaskState::Replaced, &["T-001"]),
        task("T-006", TaskState::Waiting, &["T-404"]),
    ];
    let n = unblocks(&tasks);
    let got: Vec<u32> = tasks.iter().map(|t| n[&t.id]).collect();
    assert_eq!(got, [3, 1, 1, 0, 0, 0]);
    // A long chain is one pass, not one walk per task.
    let chain: Vec<_> = (0..2000)
        .map(|i| {
            let mut t = task(&format!("T-{i:04}"), TaskState::Waiting, &[]);
            if i > 0 {
                t.deps.push(format!("T-{:04}", i - 1));
            }
            t
        })
        .collect();
    assert_eq!(unblocks(&chain)["T-0000"], 1999);
}
