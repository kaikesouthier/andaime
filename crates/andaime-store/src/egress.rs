//! Blocked requests: what agents' network profiles refused, one row per sandboxed call that
//! had any, for the panel's Network page.
//!
//! The worker counts each `shell` call's requests to its egress proxy and reports them in the
//! call's result (`metadata.egress`); the hub records the calls that had refusals here, under
//! the run of the agent whose sandbox the call ran in.

use crate::query::query_all;
use crate::{Sql, Store, StoreError, json_column, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The most refused destinations kept per call: as many as a worker reports.
const MAX_BLOCKED_HOSTS: usize = andaime_proto::MAX_BLOCKED_HOSTS;
/// The longest destination or profile name kept, in characters.
const MAX_FIELD_CHARS: usize = 300;
/// The most rows [`Store::blocked_requests`] returns.
pub const MAX_BLOCKED_ROWS: u32 = 1000;

/// One call's refused requests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedRow {
    pub id: i64,
    pub run_id: i64,
    /// When the result came in, in Unix milliseconds.
    pub at: i64,
    pub agent_id: String,
    /// The call: its exec id.
    pub exec_id: String,
    /// The network profile that refused them.
    pub profile: String,
    /// Requests the profile allowed during the call.
    pub allowed: u64,
    /// Requests it refused.
    pub blocked: u64,
    /// Up to [`MAX_BLOCKED_HOSTS`] distinct `host:port` it refused, first ones first.
    pub hosts: Vec<String>,
}

/// A run's refused requests from a moment on: the newest rows, bounded by the query's limit, and
/// every profile's total refused requests over the whole window, including rows beyond the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockedWindow {
    /// Newest first, at most the query's limit (and [`MAX_BLOCKED_ROWS`]).
    pub rows: Vec<BlockedRow>,
    /// Refused requests per profile over all the rows in the window.
    pub totals: BTreeMap<String, u64>,
}

/// A call's refused requests to record.
#[derive(Clone, Debug, Default)]
pub struct NewBlocked {
    pub exec_id: String,
    /// The agent whose sandbox the call ran in: its run gets the row.
    pub agent_id: String,
    pub profile: String,
    pub allowed: u64,
    pub blocked: u64,
    pub hosts: Vec<String>,
}

/// `s` cut to [`MAX_FIELD_CHARS`]: what a worker reports is bounded before it is kept.
fn bounded(s: &str) -> String {
    s.chars().take(MAX_FIELD_CHARS).collect()
}

fn blocked_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BlockedRow> {
    let count = |i: usize| r.get::<_, i64>(i).map(|n| u64::try_from(n).unwrap_or(0));
    Ok(BlockedRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        at: r.get(2)?,
        agent_id: r.get(3)?,
        exec_id: r.get(4)?,
        profile: r.get(5)?,
        allowed: count(6)?,
        blocked: count(7)?,
        hosts: json_column(r, 8)?,
    })
}

impl Store {
    /// Records a call's refused requests under its agent's run. A call is recorded once (a
    /// result that arrives twice changes nothing), and one of an agent the store does not know
    /// is not recorded. Returns whether a row was added.
    ///
    /// # Errors
    /// The write failed.
    pub async fn record_blocked(&self, new: NewBlocked) -> Result<bool, StoreError> {
        let hosts: Vec<String> = new.hosts.iter().take(MAX_BLOCKED_HOSTS).map(|h| bounded(h)).collect();
        let hosts = serde_json::to_string(&hosts).map_err(|_| StoreError::Encode("the blocked hosts"))?;
        let profile = bounded(&new.profile);
        let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let (allowed, blocked) = (count(new.allowed), count(new.blocked));
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO egress_blocks (run_id, at, agent_id, exec_id, profile, allowed, blocked, hosts)
                     SELECT run_id, ?1, id, ?3, ?4, ?5, ?6, ?7 FROM agents WHERE id = ?2
                     ON CONFLICT (exec_id) DO NOTHING",
                    params![now_ms(), new.agent_id, new.exec_id, profile, allowed, blocked, hosts],
                )
                .ctx("record blocked requests")
                .map(|n| n == 1)
            })
            .await
    }

    /// The run's calls with refused requests, newest first, at most `limit` (and at most
    /// [`MAX_BLOCKED_ROWS`]).
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn blocked_requests(&self, run_id: i64, limit: u32) -> Result<Vec<BlockedRow>, StoreError> {
        let limit = limit.min(MAX_BLOCKED_ROWS);
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT id, run_id, at, agent_id, exec_id, profile, allowed, blocked, hosts FROM egress_blocks
                     WHERE run_id = ?1 ORDER BY at DESC, id DESC LIMIT ?2",
                    params![run_id, limit],
                    blocked_from_row,
                    ("prepare blocked requests", "list blocked requests"),
                )
            })
            .await
    }
    /// The run's calls with refused requests at `at >= since`, newest first, at most `limit` (and
    /// at most [`MAX_BLOCKED_ROWS`]), with each profile's total over the whole window.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn blocked_window(&self, run_id: i64, since: i64, limit: u32) -> Result<BlockedWindow, StoreError> {
        let limit = limit.min(MAX_BLOCKED_ROWS);
        self.db
            .read(move |c| {
                let rows: Vec<BlockedRow> = query_all(
                    c,
                    "SELECT id, run_id, at, agent_id, exec_id, profile, allowed, blocked, hosts FROM egress_blocks
                     WHERE run_id = ?1 AND at >= ?2 ORDER BY at DESC, id DESC LIMIT ?3",
                    params![run_id, since, limit],
                    blocked_from_row,
                    ("prepare blocked requests", "list blocked requests"),
                )?;
                let totals: BTreeMap<String, u64> = query_all(
                    c,
                    "SELECT profile, CAST(TOTAL(blocked) AS INTEGER) FROM egress_blocks
                     WHERE run_id = ?1 AND at >= ?2 GROUP BY profile",
                    params![run_id, since],
                    |r| Ok((r.get::<_, String>(0)?, u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0))),
                    ("prepare blocked totals", "sum blocked requests"),
                )?
                .into_iter()
                .collect();
                Ok(BlockedWindow { rows, totals })
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NewAgent;
    use crate::testing::store;

    fn blocked(exec_id: &str, agent_id: &str, blocked: u64, hosts: &[&str]) -> NewBlocked {
        NewBlocked {
            exec_id: exec_id.into(),
            agent_id: agent_id.into(),
            profile: "builders".into(),
            allowed: 3,
            blocked,
            hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
        }
    }

    #[tokio::test]
    async fn blocked_requests_are_kept_per_call_under_the_agents_run_newest_first() {
        let (_d, s) = store().await;
        let run = s.current_run("linkshort").await.unwrap().id;
        let agent = NewAgent { id: "builder-01".into(), run_id: run, cluster: "build".into(), role: "builder".into() };
        s.upsert_agent(agent).await.unwrap();

        assert!(s.record_blocked(blocked("builder-01.1.1.0", "builder-01", 2, &["evil.example:443"])).await.unwrap());
        assert!(!s.record_blocked(blocked("builder-01.1.1.0", "builder-01", 9, &[])).await.unwrap(), "once per call");
        assert!(!s.record_blocked(blocked("ghost.1.1.0", "ghost", 1, &[])).await.unwrap(), "an unknown agent");
        let many: Vec<String> = (0..40).map(|i| format!("h{i}.example:443")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(s.record_blocked(blocked("builder-01.1.2.0", "builder-01", 40, &many)).await.unwrap());

        let rows = s.blocked_requests(run, 10).await.unwrap();
        let calls: Vec<&str> = rows.iter().map(|r| r.exec_id.as_str()).collect();
        assert_eq!(calls, ["builder-01.1.2.0", "builder-01.1.1.0"]);
        let first = &rows[1];
        assert_eq!((first.agent_id.as_str(), first.profile.as_str()), ("builder-01", "builders"));
        assert_eq!((first.allowed, first.blocked, first.run_id), (3, 2, run));
        assert_eq!(first.hosts, ["evil.example:443"]);
        assert!(first.at > 0);
        assert_eq!(rows[0].hosts.len(), MAX_BLOCKED_HOSTS, "a worker's list is bounded");
        assert_eq!(s.blocked_requests(run, 1).await.unwrap().len(), 1);
        assert!(s.blocked_requests(run + 1, 10).await.unwrap().is_empty(), "another run's are its own");

        let pruned = s.prune(now_ms() + 1).await.unwrap();
        assert_eq!(pruned.blocked, 2);
        assert!(s.blocked_requests(run, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_blocked_window_filters_by_time_lists_newest_and_counts_every_row() {
        let (_d, s) = store().await;
        let run = s.current_run("linkshort").await.unwrap().id;
        let agent = NewAgent { id: "builder-01".into(), run_id: run, cluster: "build".into(), role: "builder".into() };
        s.upsert_agent(agent).await.unwrap();
        for (i, profile) in [(1, "builders"), (2, "builders"), (3, "offline"), (4, "builders")] {
            assert!(
                s.record_blocked(NewBlocked {
                    exec_id: format!("builder-01.1.1.{i}"),
                    agent_id: "builder-01".into(),
                    profile: profile.into(),
                    allowed: 0,
                    blocked: 10,
                    hosts: vec![format!("h{i}.example:443")],
                })
                .await
                .unwrap()
            );
        }
        // Spread them out in time: the first row is older than the window, the other three are in it.
        let execs = ["builder-01.1.1.1", "builder-01.1.1.2", "builder-01.1.1.3", "builder-01.1.1.4"];
        let ats = [1_000i64, 6_000, 10_000, 11_000];
        for (exec, at) in execs.into_iter().zip(ats) {
            let exec = exec.to_owned();
            s.db.write(move |c| {
                c.execute("UPDATE egress_blocks SET at = ?1 WHERE exec_id = ?2", params![at, exec])
                    .ctx("age a blocked row")
                    .map(drop)
            })
            .await
            .unwrap();
        }
        let since = 5_000;
        let window = s.blocked_window(run, since, 1).await.unwrap();
        assert_eq!(window.rows.len(), 1, "the newest row, bounded by the limit");
        assert_eq!(window.rows[0].exec_id, "builder-01.1.1.4");
        assert_eq!(
            window.totals,
            BTreeMap::from([("builders".to_owned(), 20), ("offline".to_owned(), 10)]),
            "both profiles counted over the whole window, including the row the limit left out"
        );
        assert!(s.blocked_window(run, 20_000, 10).await.unwrap().rows.is_empty());
        assert!(s.blocked_window(run, 20_000, 10).await.unwrap().totals.is_empty());
        assert!(s.blocked_window(run + 1, 0, 10).await.unwrap().rows.is_empty());
    }
}
