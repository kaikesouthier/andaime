//! Upkeep: old history deleted, what an owner chose not to keep dropped, and the query planner's
//! statistics.
//!
//! One thread writes for everybody, so nothing here holds it for long: rows go a batch at a time,
//! each batch in its own transaction, with a pause between two for the writes that queued up.

use crate::query::{query_all, query_one, query_value};
use crate::{Sql, Store, StoreError, now_ms};
use rusqlite::{Connection, params};
use std::time::Duration;

/// The most rows one batch deletes.
const BATCH: u32 = 500;
/// Between two batches.
const PAUSE: Duration = Duration::from_millis(100);
/// In `meta`: every call that finished before this time was looked at by
/// [`Store::drop_outputs`].
const OUTPUTS_DROPPED: &str = "outputs_dropped_before";

/// The sessions whose text may still be needed, as `(agent_id, session)`: the one each agent is
/// in, and those of tasks still open, which a task that is sent back goes on from.
const LIVE_SESSIONS: &str = "SELECT s.agent_id, s.session, s.started_at FROM agent_sessions s
     LEFT JOIN agents a ON a.id = s.agent_id LEFT JOIN tasks t ON t.id = s.task_id
     WHERE s.ended_at IS NULL OR s.session = a.session OR t.state NOT IN ('merged', 'replaced')";

/// What [`Store::prune`] removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    pub events: usize,
    pub execs: usize,
    pub sessions: usize,
    /// Calls' blocked-request rows.
    pub blocked: usize,
    /// Desk cards answered or taken off.
    pub cards: usize,
}

impl Store {
    /// Deletes events, finished execs, blocked-request rows and desk cards no longer open older
    /// than `before_ms`, and expired panel sessions, so the database does not grow without bound over a long run.
    ///
    /// # Errors
    /// The write failed. What the batches before it deleted stays deleted.
    pub async fn prune(&self, before_ms: i64) -> Result<Pruned, StoreError> {
        Ok(Pruned {
            events: self
                .delete_batches(
                    "DELETE FROM events WHERE id IN (SELECT id FROM events WHERE at < ?1 LIMIT ?2)",
                    before_ms,
                    "prune events",
                )
                .await?,
            execs: self
                .delete_batches(
                    "DELETE FROM execs WHERE rowid IN
                     (SELECT rowid FROM execs WHERE done_at IS NOT NULL AND done_at < ?1 LIMIT ?2)",
                    before_ms,
                    "prune execs",
                )
                .await?,
            sessions: self
                .delete_batches(
                    "DELETE FROM panel_sessions WHERE id_hash IN
                     (SELECT id_hash FROM panel_sessions WHERE expires_at <= ?1 LIMIT ?2)",
                    now_ms(),
                    "prune sessions",
                )
                .await?,
            blocked: self
                .delete_batches(
                    "DELETE FROM egress_blocks WHERE rowid IN (SELECT rowid FROM egress_blocks WHERE at < ?1 LIMIT ?2)",
                    before_ms,
                    "prune blocked requests",
                )
                .await?,
            cards: self
                .delete_batches(
                    "DELETE FROM desk_cards WHERE id IN
                     (SELECT id FROM desk_cards WHERE state <> 'open' AND updated_at < ?1 LIMIT ?2)",
                    before_ms,
                    "prune desk cards",
                )
                .await?,
        })
    }

    /// Runs `sql`, which deletes at most `?2` rows older than `?1`, until none are left.
    async fn delete_batches(&self, sql: &'static str, before: i64, what: &'static str) -> Result<usize, StoreError> {
        let mut deleted = 0;
        loop {
            let n = self.db.write(move |c| c.execute(sql, params![before, BATCH]).ctx(what)).await?;
            deleted += n;
            if n < BATCH as usize {
                return Ok(deleted);
            }
            tokio::time::sleep(PAUSE).await;
        }
    }

    /// Drops the output of calls that finished before `before_ms`, for an owner who chose not to keep it.
    /// What was asked, where it ran, when and how it ended stay, and so does what the agents said.
    /// Returns how many calls no longer hold theirs. It goes on from where the last pass stopped, so no
    /// pass reads what an earlier one went through.
    ///
    /// Never dropped: what a session still running or a task still open goes on from (see
    /// [`LIVE_SESSIONS`]), the gate's calls since its oldest open attempt began (a restarted gate
    /// asks for them again), and those of `write` and `edit`.
    ///
    /// # Errors
    /// The read or a write failed. What the batches before it dropped stays dropped.
    pub async fn drop_outputs(&self, before_ms: i64) -> Result<usize, StoreError> {
        let mut from = self.meta(OUTPUTS_DROPPED).await?.and_then(|at| at.parse().ok()).unwrap_or(0_i64);
        let mut dropped = 0;
        loop {
            let last: Option<i64> = self
                .db
                .read(move |c| {
                    query_value(
                        c,
                        "SELECT MAX(done_at) FROM (SELECT done_at FROM execs
                         WHERE done_at IS NOT NULL AND done_at >= ?1 AND done_at < ?2 ORDER BY done_at LIMIT ?3)",
                        params![from, before_ms, BATCH],
                        |r| r.get(0),
                        "find old outputs",
                    )
                })
                .await?;
            let Some(last) = last else { return Ok(dropped) };
            let next = last.saturating_add(1);
            dropped += self
                .db
                .write(move |c| {
                    let n = c
                        .execute(
                            &format!(
                                "WITH live AS (SELECT agent_id, started_at FROM ({LIVE_SESSIONS})
                                     UNION ALL SELECT 'gate', created_at FROM gate_attempt
                                         WHERE state IN ('running', 'ready', 'landing')
                                     UNION ALL SELECT 'gate', created_at FROM gate_batch
                                         WHERE state IN ('constructing', 'checking', 'ready', 'landing')),
                                 kept AS MATERIALIZED (SELECT agent_id AS caller, MIN(started_at) AS since
                                     FROM live GROUP BY agent_id)
                                 UPDATE execs SET output = NULL
                                 WHERE done_at IS NOT NULL AND done_at >= ?1 AND done_at <= ?2 AND output IS NOT NULL
                                   AND tool NOT IN ('write', 'edit')
                                   AND NOT EXISTS (SELECT 1 FROM kept
                                                   WHERE caller = execs.requested_by AND since <= execs.done_at)"
                            ),
                            params![from, last],
                        )
                        .ctx("drop old outputs")?;
                    c.execute(
                        "INSERT INTO meta (key, value) VALUES (?1, ?2)
                         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                        params![OUTPUTS_DROPPED, next.to_string()],
                    )
                    .ctx("note the outputs dropped")?;
                    Ok(n)
                })
                .await?;
            from = next;
            tokio::time::sleep(PAUSE).await;
        }
    }

    /// Drops the messages of sessions that ended before `before_ms`: all that an agent said and was told.
    /// Returns how many went.
    ///
    /// Never dropped: those of a session still running or of a task still open, and a researcher's: its
    /// files are in no repository, so the messages with its `write` and `edit` calls are the only copy.
    ///
    /// # Errors
    /// The read or a write failed. What the batches before it dropped stays dropped.
    pub async fn drop_messages(&self, before_ms: i64) -> Result<usize, StoreError> {
        // Chosen again with each batch: work may have gone on from one of them meanwhile. Asked of one
        // session at a time, each by its key: held against the list of all [`LIVE_SESSIONS`] it
        // took twice as long.
        let old = "s.ended_at < ?1
             AND NOT EXISTS (SELECT 1 FROM agents a
                             WHERE a.id = s.agent_id AND (a.role = 'researcher' OR a.session = s.session))
             AND NOT EXISTS (SELECT 1 FROM tasks t WHERE t.id = s.task_id
                             AND (t.kind = 'research' OR t.state NOT IN ('merged', 'replaced')))";
        let list = format!(
            "SELECT s.agent_id, s.session FROM agent_sessions s WHERE {old}
             AND EXISTS (SELECT 1 FROM agent_messages m WHERE m.agent_id = s.agent_id AND m.session = s.session)"
        );
        let sessions: Vec<(String, u32)> = self
            .db
            .read(move |c| {
                let row = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?));
                query_all(c, &list, [before_ms], row, ("prepare old sessions", "list old sessions"))
            })
            .await?;
        let mut dropped = 0;
        for (agent, session) in sessions {
            loop {
                let agent = agent.clone();
                let n = self.db.write(move |c| drop_session_batch(c, old, before_ms, &agent, session)).await?;
                dropped += n;
                tokio::time::sleep(PAUSE).await;
                if n < BATCH as usize {
                    break;
                }
            }
        }
        Ok(dropped)
    }

    /// Takes the query planner's statistics again where a table changed much since. The writer
    /// uses them at once, the readers from the next start.
    ///
    /// # Errors
    /// The write failed.
    pub async fn optimize(&self) -> Result<(), StoreError> {
        self.db.write(crate::db::optimize).await
    }
}

/// Deletes up to [`BATCH`] messages of a session, if it is still one of the `old` ones.
fn drop_session_batch(
    c: &Connection,
    old: &str,
    before_ms: i64,
    agent: &str,
    session: u32,
) -> Result<usize, StoreError> {
    let still = query_one(
        c,
        &format!("SELECT 1 FROM agent_sessions s WHERE s.agent_id = ?2 AND s.session = ?3 AND {old}"),
        params![before_ms, agent, session],
        |_| Ok(()),
        "look at an old session",
    )?;
    if still.is_none() {
        return Ok(0);
    }
    c.execute(
        "DELETE FROM agent_messages WHERE agent_id = ?1 AND session = ?2 AND seq IN
         (SELECT seq FROM agent_messages WHERE agent_id = ?1 AND session = ?2 LIMIT ?3)",
        params![agent, session, BATCH],
    )
    .ctx("drop old messages")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;

    async fn seed(s: &Store, sql: &'static str) {
        s.db.write(move |c| c.execute_batch(sql).ctx("seed")).await.unwrap();
    }

    async fn list(s: &Store, sql: &'static str) -> Vec<String> {
        s.db.read(move |c| query_all(c, sql, [], |r| r.get(0), ("prepare", "read"))).await.unwrap()
    }

    const WORKER: &str = "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at)
                          VALUES ('w-01', 1, 'n', 'f', 't', 1);";

    /// The writer is free between two batches: somebody reading along sees the rows go 500 at a
    /// time, and what is not old enough stays.
    #[tokio::test]
    async fn old_history_goes_in_batches() {
        let (_d, s) = store().await;
        seed(&s, WORKER).await;
        seed(
            &s,
            "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1200)
             INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, created_at, done_at)
                 SELECT 'x' || i, 'w-01', 'read', '{}', 1, 'done', i, i FROM n;
             INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, created_at, done_at) VALUES
                 ('new', 'w-01', 'read', '{}', 1, 'done', 1, 9000), ('open', 'w-01', 'read', '{}', 1, 'sent', 1, NULL);
             INSERT INTO events (at, level, kind, title) VALUES (1, 'info', 'task', 'old'), (9000, 'info', 'task', 'new');",
        )
        .await;
        let pruning = tokio::spawn({
            let s = s.clone();
            async move { s.prune(5000).await.unwrap() }
        });
        let mut seen = Vec::new();
        while !pruning.is_finished() {
            seen.extend(list(&s, "SELECT CAST(COUNT(*) AS TEXT) FROM execs").await);
            seen.dedup();
        }
        let pruned = pruning.await.unwrap();
        assert_eq!((pruned.execs, pruned.events), (1200, 1));
        // A busy machine may let the reader in only once on the way.
        let between = |n: &String| n == "702" || n == "202";
        assert!(seen.iter().all(|n| between(n) || n == "1202" || n == "2"), "{seen:?}");
        assert!(seen.iter().any(between), "{seen:?}");
        assert_eq!(list(&s, "SELECT id FROM execs ORDER BY id").await, ["new", "open"]);
        assert_eq!(list(&s, "SELECT title FROM events").await, ["new"]);
    }

    /// Old work's bulk goes; what may still be needed, or exists nowhere else, stays.
    #[tokio::test]
    async fn what_is_dropped_by_choice_leaves_what_is_still_needed() {
        let (_d, s) = store().await;
        s.current_run("p").await.unwrap();
        seed(&s, WORKER).await;
        seed(
            &s,
            "INSERT INTO tasks (id, run_id, cluster, title, state, updated_at, kind) VALUES
                 ('T-done', 1, 'c', 't', 'merged', 1, 'build'), ('T-open', 1, 'c', 't', 'sent_back', 1, 'build'),
                 ('T-study', 1, 'c', 't', 'merged', 1, 'research');
             INSERT INTO agents (id, run_id, cluster, role, state, updated_at, session) VALUES
                 ('builder-01', 1, 'c', 'builder', 'idle', 1, 3), ('builder-02', 1, 'c', 'builder', 'idle', 1, 2),
                 ('research-01', 1, 'c', 'researcher', 'idle', 1, 2);
             INSERT INTO agent_sessions (agent_id, session, kind, task_id, started_at, ended_at) VALUES
                 ('builder-01', 1, 'task', 'T-done', 100, 199), ('builder-01', 2, 'task', 'T-open', 200, 299),
                 ('builder-01', 3, 'task', 'T-done', 300, 399),
                 ('builder-02', 1, 'task', 'T-study', 100, 199), ('builder-02', 2, 'task', 'T-done', 5000, NULL),
                 ('research-01', 1, 'task', NULL, 100, 199), ('research-01', 2, 'task', NULL, 5000, NULL);
             INSERT INTO agent_messages (agent_id, session, seq, at, message)
                 SELECT agent_id, session, seq, 1, '{}' FROM agent_sessions JOIN (SELECT 0 AS seq UNION ALL SELECT 1);
             INSERT INTO gate (id, run_id, task_id, entered_at, state) VALUES (1, 1, 'T-open', 1, 'checking');
             INSERT INTO gate_attempt (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch, plan_fp, state,
                                       created_at) VALUES (1, 1, 'T-open', 1, 0, 'd', 'b', 'p', 'running', 150);
             INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at, done_at, output) VALUES
                 ('builder-01.1.1.0', 'w-01', 'read', 'in', 1, 'done', 'builder-01', 101, 101, 'out'),
                 ('builder-01.1.2.0', 'w-01', 'write', 'in', 1, 'done', 'builder-01', 102, 102, 'out'),
                 ('builder-01.2.1.0', 'w-01', 'read', 'in', 1, 'done', 'builder-01', 201, 201, 'out'),
                 ('research-01.1.1.0', 'w-01', 'read', 'in', 1, 'failed', 'research-01', 101, 101, 'out'),
                 ('research-01.1.2.0', 'w-01', 'edit', 'in', 1, 'done', 'research-01', 102, 102, 'out'),
                 ('gate.a', 'w-01', 'shell', 'in', 1, 'done', 'gate', 101, 101, 'out'),
                 ('gate.b', 'w-01', 'shell', 'in', 1, 'done', 'gate', 160, 160, 'out'),
                 ('late', 'w-01', 'read', 'in', 1, 'done', 'owner', 1500, 1500, 'out');",
        )
        .await;

        s.db.write(|c| c.execute("UPDATE execs SET sandbox = 'box'", []).ctx("give each its sandbox")).await.unwrap();

        assert_eq!(s.drop_outputs(1000).await.unwrap(), 3);
        assert_eq!(list(&s, "SELECT DISTINCT sandbox FROM execs").await, ["box"], "where they ran stays");
        let said = "SELECT CAST(COUNT(*) AS TEXT) FROM agent_messages";
        assert_eq!(list(&s, said).await, ["14"], "what the agents said is a choice of its own");
        assert_eq!(
            list(&s, "SELECT id FROM execs WHERE output IS NULL ORDER BY id").await,
            ["builder-01.1.1.0", "gate.a", "research-01.1.1.0"],
            "not the open task's, a file written, the open attempt's or a new one"
        );
        assert_eq!(list(&s, "SELECT DISTINCT input FROM execs").await, ["in"], "what was asked stays");
        assert_eq!(s.drop_outputs(1000).await.unwrap(), 0, "a second pass finds nothing");
        assert_eq!(s.drop_outputs(2000).await.unwrap(), 1, "the next goes on from there");

        assert_eq!(s.drop_messages(1000).await.unwrap(), 2);
        assert_eq!(
            list(&s, "SELECT DISTINCT agent_id || '/' || session FROM agent_messages ORDER BY 1").await,
            ["builder-01/2", "builder-01/3", "builder-02/1", "builder-02/2", "research-01/1", "research-01/2"],
            "only the ended session of a closed build task goes"
        );
        assert_eq!(s.drop_messages(1000).await.unwrap(), 0, "a second pass finds nothing");
    }
}
