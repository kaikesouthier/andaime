//! When the dispatcher wakes, and which leases overlap.

use super::*;
use andaime_store::{AgentRow, AgentState, TaskData, TaskRow, TaskState};
use serde_json::json;

pub(super) fn task(id: &str, seq: i64, priority: &str, state: TaskState, files: &[&str]) -> TaskRow {
    TaskRow {
        id: id.into(),
        run_id: 1,
        seq,
        cluster: "build".into(),
        title: id.into(),
        kind: "build".into(),
        priority: priority.into(),
        state,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..TaskData::default() },
    }
}

pub(super) fn agent(id: &str, worker: &str) -> AgentRow {
    AgentRow {
        id: id.into(),
        run_id: 1,
        cluster: "build".into(),
        role: "builder".into(),
        state: AgentState::Idle,
        updated_at: 0,
        worker_id: Some(worker.into()),
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: json!({}),
        origin: andaime_store::AgentOrigin::Configured,
    }
}

pub(super) fn set(items: &[&str]) -> HashSet<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn lease(globs: &[&str]) -> Vec<String> {
    globs.iter().map(|g| (*g).to_owned()).collect()
}

#[test]
fn leases_compare_their_literal_prefixes() {
    assert_eq!(literal_prefix("src/links/**/*.py"), "src/links/");
    assert_eq!(literal_prefix("./tests/test_[ab].py"), "tests/test_");
    assert!(leases_overlap(&lease(&["src/links/**"]), &lease(&["src/links/store.py"])));
    assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/links/*.py"])));
    assert!(!leases_overlap(&lease(&["src/links/**"]), &lease(&["src/links.py"])));
    assert!(!leases_overlap(&lease(&["src/a/**", "docs/a.md"]), &lease(&["src/b/**", "tests/**"])));
    assert!(leases_overlap(&lease(&[]), &lease(&["anything"])), "no lease is every file");
    assert!(leases_overlap(&lease(&["src/{a,b}.py"]), &lease(&["src/c.py"])), "braces err toward waiting");
}

#[test]
fn exact_file_leases_respect_path_boundaries_and_directory_prefixes() {
    assert!(leases_overlap(&lease(&["src/a"]), &lease(&["src/a"])), "the same file overlaps itself");
    assert!(leases_overlap(&lease(&["src/a", "docs/x.md"]), &lease(&["docs/x.md"])));
    assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/ab"])), "a prefix is not a directory");
    assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/a/b"])), "a file is not its child path");
    assert!(!leases_overlap(&lease(&["src/ab"]), &lease(&["src/a"])), "the reverse also does not overlap");
    assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/a/**"])), "a file is not a directory tree");
    // A trailing slash explicitly names a directory prefix.
    assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b"])));
    assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b/c.rs"])));
    assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/ab"])));
    assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/a"])), "the directory name is not a file in it");
    assert!(leases_overlap(&lease(&["src/"]), &lease(&["src/a/b.rs"])));
    assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/"])));
}

#[test]
fn glob_leases_compare_literal_prefixes_by_boundary() {
    assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/a"])));
    assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab"])));
    assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab.rs"])));
    assert!(!leases_overlap(&lease(&["src/ab*"]), &lease(&["src/a"])), "the longer prefix cannot match a");
    assert!(!leases_overlap(&lease(&["src/a*"]), &lease(&["src/b*"])));
    assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab*"])));
    assert!(leases_overlap(&lease(&["src/a/b*"]), &lease(&["src/a*"])));
    assert!(!leases_overlap(&lease(&["src/a/b*"]), &lease(&["src/ab*"])));
    assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/ab"])));
    assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/a/b.rs"])));
    assert!(!leases_overlap(&lease(&["src/**"]), &lease(&["srcx"])), "src/ is not a prefix of srcx");
    assert!(!leases_overlap(&lease(&["src/**"]), &lease(&["src"])), "a file named src is not under src/");
    assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b*"])));
    assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/ab*"])));
}

#[test]
fn wildcard_leases_stay_conservative_and_normalize_dot_slash() {
    assert!(leases_overlap(&lease(&["./src/a"]), &lease(&["src/a"])));
    assert!(!leases_overlap(&lease(&["./src/a"]), &lease(&["src/ab"])));
    assert!(leases_overlap(&lease(&["./src/**"]), &lease(&["./src/a/b.rs"])));
    assert!(leases_overlap(&lease(&["././src/a*"]), &lease(&["src/ab"])));
    assert!(leases_overlap(&lease(&["src\\a"]), &lease(&["src/a"])), "separators normalize");
    assert!(leases_overlap(&lease(&["src/file?.py"]), &lease(&["src/file1.py"])));
    assert!(leases_overlap(&lease(&["src/file[ab].py"]), &lease(&["src/filea.py"])));
    assert!(leases_overlap(&lease(&["src/a?*"]), &lease(&["src/a"])));
    assert!(leases_overlap(&lease(&[""]), &lease(&["src/a"])), "an empty glob names any file");
    assert!(leases_overlap(&lease(&["src/{a,b}.py"]), &lease(&["src/{a,b}.py"])));
}

pub(super) fn optimistic(mut t: TaskRow) -> TaskRow {
    t.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    t
}

#[tokio::test]
async fn a_gate_event_wakes_the_dispatcher() {
    let (tx, rx) = broadcast::channel(8);
    tx.send(RunEvent::Gate).unwrap();
    let mut heard = Heard::new(rx);
    let wake = tokio::time::timeout(Duration::from_secs(1), heard.next_wake()).await.expect("gate event wakes");
    assert!(matches!(wake, Wake::Look));
}

#[tokio::test]
async fn a_passs_own_events_wake_nothing_but_any_other_does() {
    let (tx, rx) = broadcast::channel(8);
    let mut heard = Heard::new(rx);
    let event = |id: &str| RunEvent::Task { id: id.into() };
    tx.send(event("T-001")).unwrap();
    heard.catch_up();
    let quiet = Duration::from_millis(20);
    assert!(tokio::time::timeout(quiet, heard.next_wake()).await.is_err(), "the pass read what that told");

    heard.own.push(event("T-001"));
    tx.send(event("T-001")).unwrap();
    assert!(tokio::time::timeout(quiet, heard.next_wake()).await.is_err(), "its own");
    tx.send(event("T-001")).unwrap();
    let wake = tokio::time::timeout(Duration::from_secs(1), heard.next_wake()).await;
    assert!(matches!(wake, Ok(Wake::Look)), "the same task changed again");
}
