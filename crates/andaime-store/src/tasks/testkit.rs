//! Tasks and agents for the tests of this folder.

use super::helper::HelperLimits;
use super::{NewTask, TaskData};
use crate::Store;

pub(super) fn task(key: &str, deps: &[&str]) -> NewTask {
    NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData { done_test: "pytest".into(), ..TaskData::default() },
    }
}

pub(super) fn research(key: &str) -> NewTask {
    NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("research {key}"),
        kind: "research".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    }
}

pub(super) fn agent(id: &str, run_id: i64) -> crate::NewAgent {
    crate::NewAgent { id: id.into(), run_id, cluster: "build".into(), role: "builder".into() }
}

pub(super) fn leased_task(key: &str, kind: &str, files: &[&str], exclusive: &[&str], reads: &[&str]) -> NewTask {
    let list = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("task {key}"),
        kind: kind.into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            done_test: "pytest".into(),
            files: list(files),
            exclusive: list(exclusive),
            reads: list(reads),
            ..TaskData::default()
        },
    }
}

pub(super) fn helper_limits() -> HelperLimits {
    HelperLimits { enabled: true, ..HelperLimits::default() }
}

pub(super) fn helper_new(title: &str, files: &[&str]) -> NewTask {
    NewTask {
        key: "ignored".into(),
        cluster: "ignored".into(),
        title: title.into(),
        kind: "research".into(),
        priority: "improve".into(),
        deps: vec!["T-404".into()],
        data: TaskData {
            description: format!("{title} description"),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            created_by: "builder-01".into(),
            ..TaskData::default()
        },
    }
}

pub(super) async fn running_parent(s: &Store, run: i64, owner: &str, files: &[&str], priority: &str) -> String {
    let mut t = leased_task("parent", "build", files, &[], &[]);
    t.priority = priority.into();
    let id = s.add_tasks(run, vec![t]).await.unwrap().unwrap().remove(0);
    claim(s, &id, owner).await;
    id
}

async fn claim(s: &Store, id: &str, owner: &str) {
    let data = s.task(id).await.unwrap().unwrap().data;
    assert!(s.claim_task(id, owner, data).await.unwrap(), "claim {id}");
}
