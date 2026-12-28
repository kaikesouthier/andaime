//! The merge gate's own bookkeeping: where an entry's merge stands (so a restart asks the
//! worker for the same execs again instead of running them twice), and the end of an entry,
//! written in one transaction with its task.

use crate::query::{query_all, query_one};
use crate::{GateCheck, MainTest, Sql, Store, StoreError, TaskData, TaskState, TestCounts, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Where a gate entry's merge stands, kept while it is `checking`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateProgress {
    /// The merge attempt: it goes up when main moved before the merge could land, or the
    /// gate worker failed. Exec ids carry it.
    pub round: u32,
    /// The worker the round runs on.
    pub worker: Option<String>,
    /// The branch the round's merge is pushed as, named before the merge is asked for.
    pub branch: Option<String>,
    /// Infrastructure failures in a row (not the task's fault).
    pub failures: u32,
    /// Rounds lost because main moved before the merge could land.
    pub moves: u32,
    /// Audits started, over every round. Each audit's exec ids carry its number, so an audit
    /// done again after a restart never gets the answers of the one before.
    pub audits: u32,
    /// Audits that ended without a verdict.
    pub no_verdicts: u32,
    /// The project done-test's counts on the merged tree, for the tests-passing chart.
    pub sample: Option<TestCounts>,
    /// The project done-test's verdict on the merged commit: main's once the merge lands.
    /// Kept with the progress, so a restart after main moved still records it.
    pub main: Option<MainTest>,
}

/// The key in `meta` of an entry's progress.
fn progress_key(gate_id: i64) -> String {
    format!("gate_progress.{gate_id}")
}

fn encode<T: Serialize>(value: &T, what: &'static str) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|_| StoreError::Encode(what))
}

impl Store {
    /// The progress stored for a gate entry, if any.
    ///
    /// # Errors
    /// The read failed or the stored progress is corrupt.
    pub async fn gate_progress(&self, gate_id: i64) -> Result<Option<GateProgress>, StoreError> {
        let Some(text) = self.meta(&progress_key(gate_id)).await? else { return Ok(None) };
        serde_json::from_str(&text).map(Some).map_err(|_| StoreError::Encode("gate progress"))
    }

    /// Stores a gate entry's progress, before the execs it names are asked for.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_gate_progress(&self, gate_id: i64, progress: &GateProgress) -> Result<(), StoreError> {
        self.set_meta(&progress_key(gate_id), &encode(progress, "gate progress")?).await
    }

    /// Ends a gate entry merged, in one transaction: the entry with its checks and commit, the
    /// task merged with `data`, a tests-passing sample when there is one, main's verdict when
    /// the project's done-test judged the merge (`main`), and the entry's progress dropped.
    /// Returns the tasks that became ready.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_merged(
        &self,
        gate_id: i64,
        task_id: &str,
        checks: &[GateCheck],
        commit: &str,
        data: &TaskData,
        sample: Option<TestCounts>,
        main: Option<&MainTest>,
    ) -> Result<Vec<String>, StoreError> {
        let main = main.cloned();
        let checks = encode(&checks, "gate checks")?;
        let data = encode(data, "task data")?;
        let (task, commit) = (task_id.to_owned(), commit.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "UPDATE gate SET state = 'merged', checks = ?2, reason = '', commit_sha = ?3,
                         checks_commit_sha = ?3,
                         started_at = COALESCE(started_at, ?4), done_at = ?4 WHERE id = ?1",
                    params![gate_id, checks, commit, now],
                )
                .ctx("merge a gate entry")?;
                let run_id: Option<i64> = query_one(
                    c,
                    "UPDATE tasks SET state = 'merged', data = ?2, updated_at = ?3 WHERE id = ?1 RETURNING run_id",
                    params![task, data, now],
                    |r| r.get(0),
                    "merge a task",
                )?;
                crate::claims::deactivate(c, &task, now)?;
                if let (Some(run), Some(s)) = (run_id, sample) {
                    c.execute(
                        "INSERT INTO test_samples (run_id, at, passing, defined) VALUES (?1, ?2, ?3, ?4)",
                        params![run, now, s.passed, s.passed.saturating_add(s.failed)],
                    )
                    .ctx("add a test sample")?;
                }
                if let (Some(run), Some(test)) = (run_id, &main) {
                    crate::runs::put_main_test(c, run, test)?;
                }
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop gate progress")?;
                match run_id {
                    Some(run) => crate::tasks::refresh_ready(c, run),
                    None => Ok(Vec::new()),
                }
            })
            .await
    }

    /// Ends a gate entry sent back, in one transaction: the entry with its checks and reason,
    /// the task sent back with `data` and the reason (as `gate_reason` in its data), and the
    /// entry's progress dropped.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn gate_sent_back(
        &self,
        gate_id: i64,
        task_id: &str,
        checks: &[GateCheck],
        reason: &str,
        data: &TaskData,
    ) -> Result<(), StoreError> {
        self.gate_unmerged(gate_id, task_id, Some(checks), reason, None, data, TaskState::SentBack).await
    }

    /// Sends a gate entry back before any attempt of it, for a typed `cause` that is not its
    /// work's fault: like [`Store::gate_sent_back`], with the cause and its class in the task's
    /// data, as an attempt would have left them, so recovery repairs the packet.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn gate_sent_back_for(
        &self,
        gate_id: i64,
        task_id: &str,
        cause: &str,
        reason: &str,
        data: &TaskData,
    ) -> Result<(), StoreError> {
        self.gate_unmerged(gate_id, task_id, None, reason, Some(cause), data, TaskState::SentBack).await
    }

    /// Ends a gate entry held, in one transaction: like [`Store::gate_sent_back`], but the
    /// task is paused instead of going back to its owner, until the overseer or the owner
    /// hands it on. The entry keeps the checks it has when `checks` is `None`.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn gate_held(
        &self,
        gate_id: i64,
        task_id: &str,
        checks: Option<&[GateCheck]>,
        reason: &str,
        data: &TaskData,
    ) -> Result<(), StoreError> {
        self.gate_unmerged(gate_id, task_id, checks, reason, None, data, TaskState::Paused).await
    }

    /// Ends a gate entry that did not merge: the entry `sent_back` with its checks (kept when
    /// `None`) and the reason, the task in `state` with `data`, the reason and the typed `cause`
    /// if there is one, the progress dropped.
    #[allow(clippy::too_many_arguments)]
    async fn gate_unmerged(
        &self,
        gate_id: i64,
        task_id: &str,
        checks: Option<&[GateCheck]>,
        reason: &str,
        cause: Option<&str>,
        data: &TaskData,
        state: TaskState,
    ) -> Result<(), StoreError> {
        let checks = checks.map(|c| encode(&c, "gate checks")).transpose()?;
        let data = if let Some(cause) = cause {
            crate::gate_attempts::encode_unmerged_data(data, reason, cause)?
        } else {
            let mut value = serde_json::to_value(data).map_err(|_| StoreError::Encode("task data"))?;
            if let Value::Object(map) = &mut value {
                map.insert("gate_reason".into(), Value::String(reason.to_owned()));
            }
            encode(&value, "task data")?
        };
        let (task, reason) = (task_id.to_owned(), reason.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "UPDATE gate SET state = 'sent_back', checks = COALESCE(?2, checks), reason = ?3,
                         started_at = COALESCE(started_at, ?4), done_at = ?4 WHERE id = ?1",
                    params![gate_id, checks, reason, now],
                )
                .ctx("end a gate entry unmerged")?;
                c.execute(
                    "UPDATE tasks SET state = ?2, data = ?3, updated_at = ?4 WHERE id = ?1",
                    params![task, state, data, now],
                )
                .ctx("send back or hold a task")?;
                if state != TaskState::SentBack {
                    crate::claims::deactivate(c, &task, now)?;
                }
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop gate progress")?;
                Ok(())
            })
            .await
    }

    /// Why the task's latest gate entry sent it back; `None` if it was not sent back (or never
    /// entered the gate). What the owner hears when it takes the task again.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_reason(&self, task_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self.gate_reasons(task_id, 1).await?.into_iter().next())
    }

    /// When the task last came back from the gate, if it did.
    ///
    /// # Errors
    /// The read failed.
    pub async fn last_sent_back(&self, task_id: &str) -> Result<Option<i64>, StoreError> {
        let task = task_id.to_owned();
        self.db
            .read(move |c| {
                let at: Option<Option<i64>> = query_one(
                    c,
                    "SELECT MAX(done_at) FROM gate WHERE task_id = ?1 AND state = 'sent_back'",
                    [task],
                    |r| r.get(0),
                    "read when a task was sent back",
                )?;
                Ok(at.flatten())
            })
            .await
    }

    /// Why the gate sent the task back, each of its last `most` entries that came back, the newest
    /// first. Empty if the latest one did not.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_reasons(&self, task_id: &str, most: u32) -> Result<Vec<String>, StoreError> {
        let task = task_id.to_owned();
        self.db
            .read(move |c| {
                let last: Vec<(String, String)> = query_all(
                    c,
                    "SELECT state, reason FROM gate WHERE task_id = ?1 ORDER BY id DESC LIMIT ?2",
                    params![task, most],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare a task's gate entries", "read a task's gate entries"),
                )?;
                let back = |(state, _): &(String, String)| state == "sent_back";
                if !last.first().is_some_and(back) {
                    return Ok(Vec::new());
                }
                Ok(last.into_iter().filter(back).map(|(_, reason)| reason).collect())
            })
            .await
    }

    /// Why each entry of the task before `entry` came back unmerged, the oldest first.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_reasons_before(&self, task_id: &str, entry: i64) -> Result<Vec<String>, StoreError> {
        let task = task_id.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT reason FROM gate WHERE task_id = ?1 AND id < ?2 AND state = 'sent_back' ORDER BY id",
                    params![task, entry],
                    |r| r.get(0),
                    ("prepare a task's earlier gate entries", "read a task's earlier gate entries"),
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{GateState, NewTask, TaskState};

    fn task(key: &str, deps: &[&str]) -> NewTask {
        NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: format!("task {key}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: deps.iter().map(|d| (*d).to_owned()).collect(),
            data: TaskData::default(),
        }
    }

    #[tokio::test]
    async fn progress_is_kept_until_the_entry_ends() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        assert_eq!(s.gate_progress(gate).await.unwrap(), None);
        let p = GateProgress { round: 2, worker: Some("w-01".into()), ..GateProgress::default() };
        s.set_gate_progress(gate, &p).await.unwrap();
        assert_eq!(s.gate_progress(gate).await.unwrap(), Some(p));
        s.gate_sent_back(gate, "T-001", &[], "conflict", &TaskData::default()).await.unwrap();
        assert_eq!(s.gate_progress(gate).await.unwrap(), None);
    }

    /// A fault of the packet, found before any attempt: the task goes back with the typed cause
    /// its recovery reads, and with nothing on its send-back count.
    #[tokio::test]
    async fn a_packet_fault_sends_a_task_back_with_its_cause_and_no_charge() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
        let data = TaskData { done_test: "python3 -c 'x".into(), send_backs: 1, ..TaskData::default() };
        assert!(s.claim_task("T-001", "b-1", data.clone()).await.unwrap());
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        let cause = "packet_invalid_done_test_syntax";
        s.gate_sent_back_for(gate, "T-001", cause, "a single quote never closes", &data).await.unwrap();
        let entry = s.gate_row(gate).await.unwrap().unwrap();
        assert_eq!((entry.state, entry.reason.as_str()), (GateState::SentBack, "a single quote never closes"));
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.data.send_backs, t.data.done_test), (TaskState::SentBack, 1, data.done_test));
        assert_eq!(s.gate_reason("T-001").await.unwrap().as_deref(), Some("a single quote never closes"));
        assert_eq!(s.gate_failure_of_task("T-001").await.unwrap(), Some(("packet_invalid".into(), cause.into())));
    }

    #[tokio::test]
    async fn a_merge_ends_entry_and_task_together_and_frees_dependents() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        s.set_gate_progress(gate, &GateProgress::default()).await.unwrap();
        let checks = vec![GateCheck { name: "unit".into(), state: "pass".into(), ..GateCheck::default() }];
        let tests = TestCounts { passed: 7, failed: 1 };
        let data = TaskData { tests: Some(tests), ..TaskData::default() };
        let verdict = MainTest {
            commit: "abc".into(),
            passed: false,
            tests: Some(tests),
            detail: "1 failed".into(),
            at: 1,
            env: String::new(),
        };
        let ready = s.gate_merged(gate, "T-001", &checks, "abc", &data, Some(tests), Some(&verdict)).await.unwrap();
        assert_eq!(s.main_test(run).await.unwrap(), Some(verdict), "main's verdict lands with the merge");
        assert_eq!(ready, ["T-002"]);
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.data.tests), (TaskState::Merged, Some(tests)));
        let row = &s.gate_rows(run, 1).await.unwrap()[0];
        assert_eq!((row.state, row.commit_sha.as_deref(), &row.checks), (GateState::Merged, Some("abc"), &checks));
        assert!(row.started_at.is_some() && row.done_at.is_some());
        let samples = s.test_samples(run).await.unwrap();
        assert_eq!((samples[0].passing, samples[0].defined), (7, 8));
        assert_eq!(s.gate_progress(gate).await.unwrap(), None);
        assert_eq!(s.gate_reason("T-001").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_send_back_keeps_the_reason_for_the_owner() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
        assert_eq!(s.gate_reason("T-001").await.unwrap(), None);
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        let data = TaskData { send_backs: 1, ..TaskData::default() };
        s.gate_sent_back(gate, "T-001", &[], "the tests fail", &data).await.unwrap();
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.data.send_backs), (TaskState::SentBack, 1));
        assert_eq!(s.gate_reason("T-001").await.unwrap().as_deref(), Some("the tests fail"));
        let row = &s.gate_rows(run, 1).await.unwrap()[0];
        assert_eq!((row.state, row.reason.as_str()), (GateState::SentBack, "the tests fail"));
        assert!(s.test_samples(run).await.unwrap().is_empty());
        // Entering the gate again: the old reason no longer applies.
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        assert_eq!(s.gate_reason("T-001").await.unwrap(), None);
        // Sent back once more, it is told with the new one.
        s.gate_sent_back(gate, "T-001", &[], "the page is empty", &data).await.unwrap();
        assert_eq!(s.gate_reasons("T-001", 5).await.unwrap(), ["the page is empty", "the tests fail"]);
        assert_eq!(s.gate_reasons("T-001", 1).await.unwrap(), ["the page is empty"]);
        // Whoever checks it the next time reads what was wrong before, from the first time on.
        let next = s.gate_enter(run, "T-001").await.unwrap();
        assert_eq!(s.gate_reasons_before("T-001", next).await.unwrap(), ["the tests fail", "the page is empty"]);
        assert_eq!(s.gate_reasons_before("T-001", gate).await.unwrap(), ["the tests fail"]);
    }

    #[tokio::test]
    async fn a_held_entry_ends_and_pauses_its_task_keeping_its_checks() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        let checks = vec![GateCheck { name: "unit".into(), state: "pass".into(), ..GateCheck::default() }];
        s.gate_update(gate, GateState::Checking, &checks, "", None).await.unwrap();
        s.set_gate_progress(gate, &GateProgress { failures: 5, ..GateProgress::default() }).await.unwrap();
        s.gate_held(gate, "T-001", None, "the gate worker fails", &TaskData::default()).await.unwrap();
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.data.send_backs), (TaskState::Paused, 0), "held, not sent back");
        let row = &s.gate_rows(run, 1).await.unwrap()[0];
        assert_eq!(
            (row.state, row.reason.as_str(), &row.checks),
            (GateState::SentBack, "the gate worker fails", &checks)
        );
        assert!(row.done_at.is_some());
        assert_eq!(s.gate_progress(gate).await.unwrap(), None);
        assert!(s.gate_next(run).await.unwrap().is_none(), "the queue moves on");
    }
}
