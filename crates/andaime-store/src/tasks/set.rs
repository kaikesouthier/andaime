//! Single values of a task that others write: its state, its priority, its skills.

use super::claim::refresh_ready;
use super::{TaskData, encode};
use crate::query::query_one;
use crate::{Sql, Store, StoreError, TaskState, now_ms};
use rusqlite::params;

impl Store {
    /// Remembers the skills an agent was given for a task, [`TaskData::skills`]. No other field of it
    /// changes.
    ///
    /// # Errors
    /// The names cannot be encoded, or the write failed.
    pub async fn set_task_skills(&self, id: &str, skills: &[String]) -> Result<(), StoreError> {
        let skills = serde_json::to_string(skills).map_err(|_| StoreError::Encode("a task's skills"))?;
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE tasks SET data = json_set(data, '$.skills', json(?2)) WHERE id = ?1",
                    params![id, skills],
                )
                .ctx("remember a task's skills")?;
                Ok(())
            })
            .await
    }

    /// Says how many outcomes that worked wait for a task, [`TaskData::mends`]. No other field of it
    /// changes, nor when it was last touched.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_task_mends(&self, id: &str, mends: u32) -> Result<(), StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute("UPDATE tasks SET data = json_set(data, '$.mends', ?2) WHERE id = ?1", params![id, mends])
                    .ctx("say what a task mends")?;
                Ok(())
            })
            .await
    }

    /// Remembers that an agent opened a skill for a task, [`TaskData::skills_opened`], unless the task
    /// has it already. No other field of it changes.
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_opened_skill(&self, id: &str, skill: &str) -> Result<(), StoreError> {
        let (id, skill) = (id.to_owned(), skill.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE tasks SET data = json_set(data, '$.skills_opened',
                         json_insert(coalesce(json_extract(data, '$.skills_opened'), '[]'), '$[#]', ?2))
                     WHERE id = ?1
                       AND NOT EXISTS (SELECT 1 FROM json_each(data, '$.skills') WHERE value = ?2)
                       AND NOT EXISTS (SELECT 1 FROM json_each(data, '$.skills_opened') WHERE value = ?2)",
                    params![id, skill],
                )
                .ctx("remember an opened skill")?;
                Ok(())
            })
            .await
    }

    /// Sets [`TaskData::base_sha`] when it differs; does not bump `lease_rev`. Returns whether
    /// it changed. The read and write are one transaction, preserving every other field.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn set_task_base_sha(&self, id: &str, sha: &str) -> Result<bool, StoreError> {
        let (id, sha) = (id.to_owned(), sha.to_owned());
        self.db
            .write(move |c| {
                let Some(raw) = query_one(
                    c,
                    "SELECT data FROM tasks WHERE id = ?1",
                    [&id],
                    |r| r.get::<_, String>(0),
                    "read a task for its base sha",
                )?
                else {
                    return Ok(false);
                };
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                if data.base_sha == sha {
                    return Ok(false);
                }
                data.base_sha = sha;
                let encoded = encode(&data)?;
                c.execute("UPDATE tasks SET data = ?2 WHERE id = ?1", params![id, encoded])
                    .ctx("set a task's base sha")?;
                Ok(true)
            })
            .await
    }

    /// Moves a task to `state`, keeping or clearing its owner. Merging makes its dependents
    /// ready; returns the tasks that became ready. A state that no longer holds a lease
    /// (`ready`, `waiting`, `paused`, `merged`, `replaced`) releases the task's active claim in
    /// the same write.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_task_state(
        &self,
        id: &str,
        state: TaskState,
        owner: Option<Option<&str>>,
    ) -> Result<Vec<String>, StoreError> {
        let id = id.to_owned();
        let (set_owner, owner) = match owner {
            Some(o) => (true, o.map(str::to_owned)),
            None => (false, None),
        };
        self.db
            .write(move |c| {
                let now = now_ms();
                let run_id: Option<i64> = query_one(
                    c,
                    "UPDATE tasks SET state = ?2, owner = CASE WHEN ?3 THEN ?4 ELSE owner END, updated_at = ?5
                     WHERE id = ?1 RETURNING run_id",
                    params![id, state, set_owner, owner, now],
                    |r| r.get(0),
                    "set a task's state",
                )?;
                let Some(run) = run_id else { return Ok(Vec::new()) };
                if !matches!(state, TaskState::Running | TaskState::Gate | TaskState::SentBack) {
                    crate::claims::deactivate(c, &id, now)?;
                }
                if state == TaskState::Merged { refresh_ready(c, run) } else { Ok(Vec::new()) }
            })
            .await
    }

    /// Replaces a task's data. Any active claim is released in the same write: the new data
    /// may change the lease fields without the compare-and-set the lease tools use.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_task_data(&self, id: &str, data: &TaskData) -> Result<(), StoreError> {
        let id = id.to_owned();
        let data = encode(data)?;
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, data, now])
                    .ctx("set task data")?;
                crate::claims::deactivate(c, &id, now)
            })
            .await
    }

    /// # Errors
    /// The write failed.
    pub async fn set_task_priority(&self, id: &str, priority: &str) -> Result<bool, StoreError> {
        let (id, priority) = (id.to_owned(), priority.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE tasks SET priority = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, priority, now_ms()],
                )
                .ctx("set a task's priority")
                .map(|n| n == 1)
            })
            .await
    }
}
