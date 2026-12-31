//! Gives back the room of finished tasks.
//!
//! An agent works on each task in a checkout of its own, with the packages it installed and what
//! it built: up to half a gigabyte. Merged or given up, a task needs none of it, yet the worker
//! that has it cannot tell that. So the controller asks each worker now and then which it keeps,
//! and names those whose task is over. The worker removes them, with its guards: work that was
//! never pushed stays, without what the project ignores and any agent can make again.

use super::gate::{ExecCall, GateError, GateExec};
use super::host::task_dir;
use super::{RunCtx, repo};
use andaime_store::{AgentRow, now_ms};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How often it looks whether a worker is due.
const EVERY: Duration = Duration::from_secs(60);
/// A worker that had nothing left to clear away is asked again after this long.
const REST: Duration = Duration::from_secs(600);
/// A checkout that had to stay, whole or in part, is tried again after this long.
const AGAIN: Duration = Duration::from_secs(6 * 3600);
/// So long after its end a task's checkout goes, and on a disk that is nearly full.
const GRACE_SECS: u32 = 3600;
const SHORT_GRACE_SECS: u32 = 300;
/// The most checkouts one call names; the worker ends by its own time before.
const AT_ONCE: usize = 200;
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Clears the run's finished tasks away from its workers, until the controller stops.
pub async fn run_tidier(ctx: RunCtx, exec: Arc<dyn GateExec>) {
    let mut tidier = Tidier::new(ctx, exec);
    loop {
        tidier.go(now_ms()).await;
        tokio::select! {
            () = tidier.ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(EVERY) => {}
        }
    }
}

struct Tidier {
    ctx: RunCtx,
    exec: Arc<dyn GateExec>,
    /// Until when a worker is left alone.
    rests: HashMap<String, Instant>,
    /// Until when a checkout that had to stay is, by its worker.
    stays: HashMap<(String, String), Instant>,
}

/// What one round did on a worker.
#[derive(Debug, Default, PartialEq, Eq)]
struct Done {
    removed: usize,
    stripped: Vec<String>,
    kept: Vec<String>,
    /// Nothing is left that could go now.
    all: bool,
    /// The worker's disk was still short after the round: it is asked again next minute.
    short: bool,
}

impl Tidier {
    fn new(ctx: RunCtx, exec: Arc<dyn GateExec>) -> Self {
        Self { ctx, exec, rests: HashMap::new(), stays: HashMap::new() }
    }

    /// One round, at `at` in the store's time, on every worker that is due.
    async fn go(&mut self, at: i64) {
        let now = Instant::now();
        self.rests.retain(|_, until| *until > now);
        self.stays.retain(|_, until| *until > now);
        let due = |w: &String| {
            let able = self.exec.worker_info(w).is_some_and(|info| info.task_cleanup);
            let left_alone = self.ctx.settings.exclude_workers.contains(w) || self.rests.contains_key(w);
            able && !left_alone && self.exec.stays(w)
        };
        let workers: Vec<String> = self.exec.tidied().into_iter().filter(due).collect();
        let rounds = futures::future::join_all(workers.iter().map(|w| self.tidy(w, at))).await;
        for (worker, done) in workers.into_iter().zip(rounds) {
            let done = match done {
                Ok(done) => done,
                Err(GateError::Stopped) => return,
                Err(error) => {
                    tracing::warn!(worker, %error, "finished tasks could not be cleared away");
                    self.rests.insert(worker, now + REST);
                    continue;
                }
            };
            let (stripped, kept) = (done.stripped.len(), done.kept.len());
            if done.removed + stripped + kept > 0 {
                tracing::info!(worker, removed = done.removed, stripped, kept, "finished tasks were cleared away");
            }
            for dir in done.stripped.into_iter().chain(done.kept) {
                self.stays.insert((worker.clone(), dir), now + AGAIN);
            }
            if done.short {
                tracing::warn!(worker, "the worker's disk is still short after clearing finished tasks");
                // No rest: the next minute's round tries again while the worker's own hygiene runs.
            } else if done.all {
                self.rests.insert(worker, now + REST);
            }
        }
    }

    async fn tidy(&self, worker: &str, at: i64) -> Result<Done, GateError> {
        let short = self.exec.worker_info(worker).is_some_and(|w| w.short_of_disk);
        let grace = if short { SHORT_GRACE_SECS } else { GRACE_SECS };
        let kept = self.ask(worker, "list", repo::task_checkouts_input(grace)).await?;
        let project = &self.ctx.settings.project;
        let over = self.ctx.store.project_tasks_over(project, at - i64::from(grace) * 1000).await?;
        let known = self.ctx.store.project_task_ids(project).await?;
        let agents = self.ctx.store.agents(self.ctx.run_id).await?;
        let on: HashMap<&str, &AgentRow> = agents.iter().map(|a| (a.id.as_str(), a)).collect();
        let mut dirs = self.finished(worker, &kept, &over);
        self.stale_agent_checkouts(worker, &kept, &known, &over, &on, &mut dirs);
        self.unknown_checkouts(&kept, &known, &mut dirs);
        let mut seen = HashSet::new();
        dirs.retain(|dir| seen.insert(dir.clone()));
        if dirs.is_empty() {
            return Ok(Done { all: true, short, ..Done::default() });
        }
        let left = dirs.len() > AT_ONCE;
        dirs.truncate(AT_ONCE);
        let answer = self.ask(worker, "clear", repo::tidy_checkouts_input(&dirs, grace)).await?;
        let list = |name: &str| answer.get(name).and_then(Value::as_array).cloned().unwrap_or_default();
        let texts = |of: Vec<Value>| of.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect::<Vec<_>>();
        let (removed, stripped) = (list("removed").len(), texts(list("stripped")));
        let kept: Vec<String> = list("kept")
            .iter()
            .filter_map(|k| {
                let dir = k.get("dir")?.as_str()?;
                let why = k.get("why").and_then(Value::as_str).unwrap_or_default();
                tracing::debug!(worker, dir, why, "a finished task's checkout stays");
                Some(dir.to_owned())
            })
            .collect();
        let all = !left && removed + stripped.len() + kept.len() >= dirs.len();
        let short = answer.get("short_of_disk").and_then(Value::as_bool).unwrap_or(short);
        Ok(Done { removed, stripped, kept, all, short })
    }

    /// Checkouts of tasks this project's store still knows, but whose agent is no longer on
    /// `worker` (moved, evacuated, retired or gone): the copy there can never be used again. The
    /// worker's guarded cleanup still refuses to delete uncommitted or unpushed work.
    fn stale_agent_checkouts(
        &self,
        worker: &str,
        answer: &Value,
        known: &HashSet<String>,
        over: &HashSet<String>,
        on: &HashMap<&str, &AgentRow>,
        dirs: &mut Vec<String>,
    ) {
        let Some(agents) = answer.get("agents").and_then(Value::as_object) else { return };
        for (agent, tasks) in agents {
            if self.ctx.names.plain(agent).is_none() {
                continue;
            }
            let Some(row) = on.get(agent.as_str()) else { continue };
            if !row.is_retired() && row.worker_id.as_deref() == Some(worker) {
                continue;
            }
            let tasks = tasks.as_array().into_iter().flatten().filter_map(Value::as_str);
            for task in tasks {
                if known.contains(task) && !over.contains(task) {
                    dirs.push(task_dir(agent, task));
                }
            }
        }
    }

    /// Checkout folders of tasks this project's store does not know at all (from before a store
    /// reset or a lost project): only those the worker reported as old enough go, and its guarded
    /// cleanup still keeps any uncommitted or unpushed work.
    fn unknown_checkouts(&self, answer: &Value, known: &HashSet<String>, dirs: &mut Vec<String>) {
        let Some(older) = answer.get("older").and_then(Value::as_object) else { return };
        for (agent, tasks) in older {
            if self.ctx.names.plain(agent).is_none() {
                continue;
            }
            let tasks = tasks.as_array().into_iter().flatten().filter_map(Value::as_str);
            for task in tasks {
                if !known.contains(task) {
                    dirs.push(task_dir(agent, task));
                }
            }
        }
    }

    /// Of the checkouts in a worker's answer, those of this project's agents whose task is over.
    fn finished(&self, worker: &str, answer: &Value, over: &HashSet<String>) -> Vec<String> {
        let Some(agents) = answer.get("agents").and_then(Value::as_object) else { return Vec::new() };
        let ours = agents.iter().filter(|(agent, _)| self.ctx.names.plain(agent).is_some());
        ours.flat_map(|(agent, tasks)| {
            let tasks = tasks.as_array().into_iter().flatten().filter_map(Value::as_str);
            tasks.filter(|task| over.contains(*task)).map(move |task| task_dir(agent, task))
        })
        .filter(|dir| !self.stays.contains_key(&(worker.to_owned(), dir.clone())))
        .collect()
    }

    async fn ask(&self, worker: &str, what: &str, input: Value) -> Result<Value, GateError> {
        let call = ExecCall {
            worker: worker.to_owned(),
            id: format!("tidy.{what}.{}", repo::new_ulid()),
            tool: "repo".into(),
            input,
            cwd: None,
            timeout: CALL_TIMEOUT,
        };
        let out = self.exec.exec(call, &self.ctx.shutdown).await?;
        repo::repo_answer(what, &out).map_err(GateError::Worker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::RunSettings;
    use crate::run::gate::GateWorker;
    use crate::run::plan::testkit::Kit;
    use andaime_core::ToolOutput;
    use andaime_store::{AgentState, TaskState};
    use serde_json::json;
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    /// Past the grace of a task that ended just now.
    const LATER: i64 = 2 * 3_600_000;

    /// A worker that has the checkouts in `agents`, old folders in `older`, and whether it is short.
    struct Worker {
        agents: Value,
        older: Value,
        short: bool,
        info: GateWorker,
        /// What it was told to clear away, by call.
        told: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl GateExec for Worker {
        fn workers(&self) -> Vec<String> {
            vec!["w-1".into()]
        }

        fn worker_info(&self, _worker: &str) -> Option<GateWorker> {
            Some(self.info.clone())
        }

        async fn exec(&self, call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
            if call.input["action"] == "task_checkouts" {
                let mut answer = json!({"agents": self.agents});
                if !self.older.is_null() {
                    answer["older"] = self.older.clone();
                }
                return Ok(ToolOutput::ok(answer.to_string()));
            }
            assert_eq!(call.input["action"], "tidy_checkouts");
            let dirs: Vec<String> = serde_json::from_value(call.input["dirs"].clone()).unwrap();
            self.told.lock().unwrap().push(dirs.clone());
            // The first of them holds work that is nowhere else.
            let (first, rest) = dirs.split_first().unwrap();
            Ok(ToolOutput::ok(
                json!({"removed": rest, "stripped": [first], "kept": [], "short_of_disk": self.short}).to_string(),
            ))
        }
    }

    async fn with_worker(info: GateWorker) -> (Kit, Arc<Worker>, Tidier) {
        let kit = Kit::new().await;
        let store = &kit.ctx.store;
        let mut ids = Vec::new();
        for title in ["one", "two", "three", "four"] {
            ids.push(kit.add_task(title).await);
        }
        for id in &ids[..3] {
            store.set_task_state(id, TaskState::Merged, None).await.unwrap();
        }
        // The last stays open, one is of no task of this run, and another project has its own agents.
        let mut all = ids.clone();
        all.push("T-9999".into());
        let agents = json!({"builder-01": all, "other_builder-01": ids});
        let short = info.short_of_disk;
        let worker = Arc::new(Worker { agents, older: Value::Null, short, info, told: Mutex::default() });
        let tidier = Tidier::new(kit.ctx.clone(), Arc::clone(&worker) as Arc<dyn GateExec>);
        (kit, worker, tidier)
    }

    fn able() -> GateWorker {
        GateWorker { id: "w-1".into(), task_cleanup: true, ..GateWorker::default() }
    }

    #[tokio::test]
    async fn only_this_projects_finished_tasks_go() {
        let (kit, _worker, tidier) = with_worker(able()).await;
        let over = kit.ctx.store.tasks_over(kit.ctx.run_id, now_ms() + 1).await.unwrap();
        assert_eq!(over.len(), 3, "{over:?}");
        let answer = tidier.ask("w-1", "list", repo::task_checkouts_input(0)).await.unwrap();
        let dirs = tidier.finished("w-1", &answer, &over);
        assert_eq!(dirs.len(), 3, "{dirs:?}");
        assert!(dirs.iter().all(|d| d.starts_with("agents/builder-01/T-")), "{dirs:?}");
        let young = kit.ctx.store.tasks_over(kit.ctx.run_id, now_ms() - 60_000).await.unwrap();
        assert!(young.is_empty(), "they ended just now");
    }

    #[tokio::test]
    async fn a_worker_rests_when_nothing_is_left_and_an_old_one_is_not_asked() {
        let (_kit, worker, mut tidier) = with_worker(able()).await;
        tidier.go(now_ms()).await;
        assert!(worker.told.lock().unwrap().is_empty(), "their grace is not over");
        assert!(tidier.rests.contains_key("w-1"));

        let (_kit, worker, mut tidier) = with_worker(GateWorker { task_cleanup: false, ..able() }).await;
        tidier.go(LATER + now_ms()).await;
        assert!(worker.told.lock().unwrap().is_empty() && tidier.rests.is_empty());

        let (_kit, worker, mut tidier) = with_worker(able()).await;
        let settings = RunSettings { exclude_workers: vec!["w-1".into()], ..(*tidier.ctx.settings).clone() };
        tidier.ctx.settings = Arc::new(settings);
        tidier.go(LATER + now_ms()).await;
        assert!(worker.told.lock().unwrap().is_empty() && tidier.rests.is_empty(), "not a worker of this project");
    }

    #[tokio::test]
    async fn what_had_to_stay_is_not_tried_again_at_once() {
        let (_kit, worker, mut tidier) = with_worker(able()).await;
        tidier.go(LATER + now_ms()).await;
        let told = worker.told.lock().unwrap().remove(0);
        assert_eq!(told.len(), 3);
        assert!(tidier.stays.contains_key(&("w-1".into(), told[0].clone())));
        tidier.rests.clear();
        tidier.go(LATER + now_ms()).await;
        assert_eq!(*worker.told.lock().unwrap(), [told[1..].to_vec()], "the fake still names the removed ones");
    }

    #[tokio::test]
    async fn checkouts_of_agents_moved_away_or_retired_go_but_one_paused_here_stays() {
        let kit = Kit::new().await;
        let store = &kit.ctx.store;
        let moved = kit.add_task("moved").await;
        let paused = kit.add_task("paused").await;
        kit.add_agent("builder-01").await;
        kit.add_agent("builder-02").await;
        store.set_agent_work("builder-01", Some(&moved), Some("w-2")).await.unwrap();
        store.set_agent_work("builder-02", Some(&paused), Some("w-1")).await.unwrap();
        store.set_agent_hold("builder-02", AgentState::Paused, "owner").await.unwrap();
        let agents = json!({"builder-01": [moved], "builder-02": [paused]});
        let worker =
            Arc::new(Worker { agents, older: Value::Null, short: false, info: able(), told: Mutex::default() });
        let mut tidier = Tidier::new(kit.ctx.clone(), Arc::clone(&worker) as Arc<dyn GateExec>);
        tidier.go(now_ms() + 1000).await;
        let told = worker.told.lock().unwrap().clone();
        assert_eq!(told, vec![vec!["agents/builder-01/T-001".to_owned()]], "only the copy on the old worker goes");
        assert!(told.iter().flatten().all(|d| !d.contains("builder-02")), "a paused task on this worker stays");
    }

    #[tokio::test]
    async fn old_folders_of_tasks_the_store_does_not_know_go_while_known_open_ones_stay() {
        let kit = Kit::new().await;
        let open = kit.add_task("open").await;
        let agents = json!({"builder-01": [open]});
        let older = json!({"builder-01": [open, "T-7777"]});
        let worker = Arc::new(Worker { agents, older, short: false, info: able(), told: Mutex::default() });
        let mut tidier = Tidier::new(kit.ctx.clone(), Arc::clone(&worker) as Arc<dyn GateExec>);
        tidier.go(now_ms() + 1000).await;
        assert_eq!(
            *worker.told.lock().unwrap(),
            [vec!["agents/builder-01/T-7777".to_owned()]],
            "an old unknown task folder goes; a known open task's checkout stays"
        );
    }

    #[tokio::test]
    async fn a_short_worker_is_asked_again_next_round_even_when_this_round_had_nothing_to_remove() {
        let (_kit, worker, mut tidier) = with_worker(GateWorker { short_of_disk: true, ..able() }).await;
        tidier.go(LATER + now_ms()).await;
        assert!(!worker.told.lock().unwrap().is_empty());
        assert!(!tidier.rests.contains_key("w-1"), "a short worker is asked again next minute");
        // Nothing to remove, but the worker is still short: no ten-minute rest either.
        let kit = Kit::new().await;
        let quiet = Arc::new(Worker {
            agents: json!({"builder-01": ["T-9999"]}),
            older: Value::Null,
            short: true,
            info: GateWorker { short_of_disk: true, ..able() },
            told: Mutex::default(),
        });
        let mut tidier = Tidier::new(kit.ctx.clone(), Arc::clone(&quiet) as Arc<dyn GateExec>);
        tidier.go(now_ms() + 1000).await;
        assert!(!tidier.rests.contains_key("w-1"), "still short: no ten-minute rest");
    }
}
