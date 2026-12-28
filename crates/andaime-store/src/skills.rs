//! How work with each skill went, counted from the tasks that had one.
//!
//! A task remembers its skills as `name@version` ([`TaskData::skills`](crate::TaskData::skills) and
//! [`TaskData::skills_opened`](crate::TaskData::skills_opened)). Everything here comes from one walk
//! over the tasks: there are thousands of them, and most of the time goes into reading their data,
//! so the walk takes out the few values it needs and leaves the rest unread.

use crate::query::query_all;
use crate::{Sql, Store, StoreError, TaskState};
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::HashMap;

/// So many of the last tasks are named for each skill of a project.
pub const SKILL_TASKS: usize = 10;

/// How many tasks had a skill, and how those of them went that are done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SkillCount {
    pub tasks: usize,
    /// Of `tasks`, those that did not come with it: their agent opened it.
    pub opened: usize,
    /// Of `tasks`, those that are on main.
    pub landed: usize,
    /// Of `landed`, those that were sent back at least once before.
    pub sent_back: usize,
    /// When the last of `tasks` changed.
    pub last_at: Option<i64>,
}

impl SkillCount {
    /// Both together, of different tasks.
    pub fn add(&mut self, other: &Self) {
        self.tasks += other.tasks;
        self.opened += other.opened;
        self.landed += other.landed;
        self.sent_back += other.sent_back;
        self.last_at = self.last_at.max(other.last_at);
    }
}

/// A task that had a skill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillTask {
    pub id: String,
    pub title: String,
    pub state: TaskState,
    pub at: i64,
    /// Its agent opened the skill; it did not come with the task.
    pub opened: bool,
    /// It was sent back at least once.
    pub sent_back: bool,
}

/// How work with one skill went in one project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillUse {
    pub project: String,
    pub skill: String,
    pub all: SkillCount,
    pub versions: HashMap<String, SkillCount>,
    /// The last tasks that had it, the newest first; at most [`SKILL_TASKS`].
    pub last: Vec<SkillTask>,
}

impl SkillUse {
    /// Names `task` among the last ones, if it is one.
    fn remember(&mut self, task: SkillTask) {
        let place = self.last.partition_point(|t| t.at >= task.at);
        if place < SKILL_TASKS {
            self.last.insert(place, task);
            self.last.truncate(SKILL_TASKS);
        }
    }
}

/// Reads the value that `rest` begins with; what comes after it stays unread.
fn value<T: for<'a> Deserialize<'a>>(rest: &str) -> Option<T> {
    serde_json::Deserializer::from_str(rest).into_iter().next()?.ok()
}

/// Whether the merge gate sent a task back. One that is handed out again starts to count anew, but
/// it keeps what it was held for.
fn was_sent_back(data: &str) -> bool {
    data.rsplit_once("\"send_backs\":").and_then(|(_, rest)| value::<u32>(rest)).is_some_and(|n| n > 0)
        || data.contains("\"held_for\":[{")
}

/// The skills in a task's data: name, version, and whether its agent opened it. Those it came with
/// are first.
///
/// Whether there are any is asked first, as that is by far the fastest search. They stand behind
/// the long texts, so they are then looked for from the end. A quote within a text is escaped:
/// `"skills":` is the key and nothing else.
fn skills_in(data: &str) -> Vec<(String, String, bool)> {
    let list = |key, opened| {
        let found = if data.contains(key) { data.rsplit_once(key) } else { None };
        let found: Vec<String> = found.and_then(|(_, rest)| value(rest)).unwrap_or_default();
        found.into_iter().filter_map(move |id| id.split_once('@').map(|(n, v)| (n.to_owned(), v.to_owned(), opened)))
    };
    list("\"skills\":", false).chain(list("\"skills_opened\":", true)).collect()
}

impl Store {
    /// How work with each skill went, in every project.
    ///
    /// # Errors
    /// The read failed.
    pub async fn skill_uses(&self) -> Result<Vec<SkillUse>, StoreError> {
        self.db.read(count).await
    }
}

fn count(c: &Connection) -> Result<Vec<SkillUse>, StoreError> {
    let what = "count the tasks of each skill";
    let runs: HashMap<i64, String> =
        query_all(c, "SELECT id, project FROM runs", [], |r| Ok((r.get(0)?, r.get(1)?)), (what, what))?
            .into_iter()
            .collect();
    let mut uses: HashMap<(&str, String), SkillUse> = HashMap::new();
    let mut tasks = c.prepare_cached("SELECT run_id, data, id, title, state, updated_at FROM tasks").ctx(what)?;
    let mut rows = tasks.query([]).ctx(what)?;
    while let Some(row) = rows.next().ctx(what)? {
        let Ok(data) = row.get_ref(1).ctx(what)?.as_str() else { continue };
        let had = skills_in(data);
        if had.is_empty() {
            continue;
        }
        let run: i64 = row.get(0).ctx(what)?;
        let Some(project) = runs.get(&run) else { continue };
        let task = SkillTask {
            id: row.get(2).ctx(what)?,
            title: row.get(3).ctx(what)?,
            state: row.get(4).ctx(what)?,
            at: row.get(5).ctx(what)?,
            opened: false,
            sent_back: was_sent_back(data),
        };
        let landed = task.state == TaskState::Merged;
        let one = |opened: bool| SkillCount {
            tasks: 1,
            opened: usize::from(opened),
            landed: usize::from(landed),
            sent_back: usize::from(landed && task.sent_back),
            last_at: Some(task.at),
        };
        for (n, (skill, version, opened)) in had.iter().enumerate() {
            let used = uses.entry((project, skill.clone())).or_default();
            used.versions.entry(version.clone()).or_default().add(&one(*opened));
            // Two versions of one skill are one task that had it.
            if had.iter().take(n).all(|(other, ..)| other != skill) {
                used.all.add(&one(*opened));
                used.remember(SkillTask { opened: *opened, ..task.clone() });
            }
        }
    }
    let named =
        |((project, skill), used): ((&str, String), SkillUse)| SkillUse { project: project.to_owned(), skill, ..used };
    Ok(uses.into_iter().map(named).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FailureClass, FailureInfo, NewTask, TaskData};

    fn new_task(key: &str, data: TaskData) -> NewTask {
        NewTask {
            key: key.into(),
            cluster: "core".into(),
            title: format!("Task {key}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data,
        }
    }

    fn skills(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[tokio::test]
    async fn work_with_a_skill_is_counted_by_project_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("t.db")).await.unwrap();
        let shop = s.new_run("shop").await.unwrap().id;
        let blog = s.new_run("blog").await.unwrap().id;
        let held = FailureInfo { class: FailureClass::TaskCode, ..FailureInfo::default() };
        // A text that quotes the very keys that are looked for.
        let decoy = r#"Set "skills":["backend@9"], "send_backs":7 and "held_for":[{ in the file"#;
        let data = |with: &[&str], opened: &[&str], send_backs: u32| TaskData {
            description: decoy.into(),
            skills: skills(with),
            skills_opened: skills(opened),
            send_backs,
            ..TaskData::default()
        };
        let ids = s
            .add_tasks(
                shop,
                vec![
                    new_task("a", data(&["backend@1", "frontend@1"], &[], 2)),
                    new_task("b", data(&["backend@2"], &["backend@1", "money@1"], 0)),
                    new_task("c", TaskData { held_for: vec![held], ..data(&["backend@2"], &[], 0) }),
                    new_task("d", data(&["backend@2"], &[], 1)),
                    new_task("e", data(&[], &[], 3)),
                ],
            )
            .await
            .unwrap()
            .unwrap();
        for id in &ids[..3] {
            s.set_task_state(id, TaskState::Merged, None).await.unwrap();
        }
        s.add_tasks(blog, vec![new_task("z", data(&["backend@2"], &[], 0))]).await.unwrap().unwrap();

        let uses = s.skill_uses().await.unwrap();
        let of = |project: &str, skill: &str| uses.iter().find(|u| u.project == project && u.skill == skill).unwrap();
        let count = |c: &SkillCount| (c.tasks, c.opened, c.landed, c.sent_back);
        let backend = of("shop", "backend");
        assert_eq!(count(&backend.all), (4, 0, 3, 2), "one that was held and handed out again was sent back too");
        assert_eq!(count(&backend.versions["1"]), (2, 1, 2, 1));
        assert_eq!(count(&backend.versions["2"]), (3, 0, 2, 1));
        assert_eq!(count(&of("shop", "money").all), (1, 1, 1, 0));
        assert_eq!(count(&of("blog", "backend").all), (1, 0, 0, 0));
        assert_eq!(uses.len(), 4, "a text that quotes a key counts for nothing");

        let money = &of("shop", "money").last;
        assert_eq!((money.len(), &money[0].id, money[0].opened, money[0].sent_back), (1, &ids[1], true, false));
        assert_eq!(money[0].title, "Task b");
        assert!(backend.last.iter().find(|t| t.id == ids[3]).unwrap().sent_back, "also one that is not done");
        assert!(backend.last.is_sorted_by(|a, b| a.at >= b.at) && backend.all.last_at == Some(backend.last[0].at));
    }

    #[test]
    fn only_the_last_tasks_are_named() {
        let mut used = SkillUse::default();
        for at in (0..40).chain([35, 3]) {
            let id = format!("T-{at}");
            used.remember(SkillTask {
                id,
                title: String::new(),
                state: TaskState::Merged,
                at,
                opened: false,
                sent_back: false,
            });
        }
        let at: Vec<i64> = used.last.iter().map(|t| t.at).collect();
        assert_eq!(at, [39, 38, 37, 36, 35, 35, 34, 33, 32, 31]);
    }

    /// How long the walk takes on a large database. Run it on an optimized build:
    /// `cargo test -p andaime-store --release -- --ignored --nocapture skills_of_many_tasks`.
    #[tokio::test]
    #[ignore = "measures; it proves nothing on a busy machine"]
    #[allow(clippy::print_stderr)]
    async fn the_skills_of_many_tasks_are_counted_fast() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("t.db")).await.unwrap();
        let runs = [s.new_run("shop").await.unwrap().id, s.new_run("blog").await.unwrap().id];
        let all = ["backend", "frontend", "databases", "tests", "money", "security", "texts", "operations"];
        for batch in 0..100usize {
            let tasks = (0..200usize).map(|n| {
                let i = batch * 200 + n;
                let pick = |k: usize| format!("{}@{:08x}", all[(i / k) % all.len()], i / 2_000);
                new_task(
                    &format!("k{i}"),
                    TaskData {
                        description: "What the page must do, and how somebody sees that it does it. ".repeat(20),
                        contract: "The names of the fields and what each may hold. ".repeat(12),
                        done_test: "python -m pytest -q tests/test_page.py".into(),
                        files: (0..6).map(|f| format!("core/part{f}/module_{i}.py")).collect(),
                        actual_files: (0..6).map(|f| format!("core/part{f}/module_{i}.py")).collect(),
                        send_backs: u32::try_from(i % 3).unwrap(),
                        // The first quarter is from before there were skills.
                        skills: if i < 5_000 { Vec::new() } else { vec![pick(1), pick(3)] },
                        skills_opened: if i % 5 == 0 && i >= 5_000 { vec![pick(7)] } else { Vec::new() },
                        ..TaskData::default()
                    },
                )
            });
            let ids = s.add_tasks(runs[batch % 2], tasks.collect()).await.unwrap().unwrap();
            // At once, so that they share their commits.
            let mut landing = tokio::task::JoinSet::new();
            for id in ids.into_iter().skip(20) {
                let s = s.clone();
                landing.spawn(async move { s.set_task_state(&id, TaskState::Merged, None).await });
            }
            assert!(landing.join_all().await.iter().all(Result::is_ok));
        }
        let bytes = std::fs::metadata(dir.path().join("t.db")).unwrap().len();
        eprintln!("20000 tasks, the file holds {} MB", bytes / 1_000_000);
        for _ in 0..6 {
            let start = std::time::Instant::now();
            let uses = s.skill_uses().await.unwrap();
            eprintln!("{} skills by project in {:?}", uses.len(), start.elapsed());
        }
    }
}
