//! The looks at a project's pages: what they were called with, and what they showed.

use crate::query::{query_all, query_one};
use crate::{Store, StoreError, json_column};
use andaime_core::Picture;
use rusqlite::params;
use serde_json::Value;

/// A look that showed pages of a project.
#[derive(Clone, Debug, PartialEq)]
pub struct ShownLook {
    /// What it was called with.
    pub input: Value,
    /// The checkout it was made in.
    pub cwd: Option<String>,
    /// The pages that the project had; `None` if the look did not say.
    pub opened: Option<Vec<String>>,
    /// Those of them where the sign-in page came up instead.
    pub turned_away: Vec<String>,
}

/// The pages of a look where the sign-in page came up instead, as what it `found` says.
#[must_use]
pub fn turned_away(found: &Value) -> Vec<String> {
    let found = found.as_array().into_iter().flatten();
    let away = found.filter(|problem| problem.get("kind").and_then(Value::as_str) == Some("sign_in"));
    away.filter_map(|problem| Some(problem.get("page")?.as_str()?.to_owned())).collect()
}

/// A look at the project's pages: who took it, in which checkout, and what it showed.
#[derive(Clone, Debug, PartialEq)]
pub struct LookRow {
    pub agent: String,
    pub cwd: Option<String>,
    pub at: i64,
    pub pictures: Vec<Picture>,
}

pub(super) const LAST_LOOK_OF: &str = "SELECT input FROM execs INDEXED BY execs_looks
     WHERE created_at >= ?1 AND tool = 'look' AND state = 'done'
       AND cwd LIKE ?2 AND json_extract(output, '$.metadata.looked') = 1
     ORDER BY created_at DESC, rowid DESC LIMIT 1";

pub(super) const LOOKS_THAT_SHOWED: &str =
    "SELECT input, cwd, json_extract(output, '$.metadata.opened'), json_extract(output, '$.metadata.found')
     FROM execs INDEXED BY execs_looks_by
     WHERE created_at >= ?1 AND tool = 'look' AND state = 'done'
       AND json_extract(output, '$.metadata.looked') = 1
       AND requested_by IN (SELECT id FROM agents WHERE run_id = ?2)
     ORDER BY created_at DESC, rowid DESC LIMIT ?3";

/// Which looks are the latest comes from the index alone; only their rows are read, which are long.
pub(super) const NEWEST_LOOKS: &str =
    "SELECT requested_by, cwd, created_at, json_extract(output, '$.images') FROM execs
     WHERE rowid IN (SELECT rowid FROM execs INDEXED BY execs_looks_by
                     WHERE tool = 'look' AND state = 'done'
                       AND requested_by IN (SELECT id FROM agents WHERE run_id = ?1)
                     ORDER BY created_at DESC LIMIT ?2)
       AND json_array_length(output, '$.images') > 0
     ORDER BY created_at DESC, rowid DESC LIMIT ?3";

/// One caller's looks in the checkouts of one folder, likewise.
pub(super) const LOOKS_IN: &str = "SELECT requested_by, cwd, created_at, json_extract(output, '$.images') FROM execs
     WHERE rowid IN (SELECT rowid FROM execs INDEXED BY execs_looks_by
                     WHERE tool = 'look' AND state = 'done' AND requested_by = ?1 AND created_at >= ?3
                       AND substr(cwd, 1, length(?2)) = ?2
                     ORDER BY created_at DESC LIMIT ?4)
       AND json_array_length(output, '$.images') > 0
     ORDER BY created_at DESC, rowid DESC LIMIT ?5";

fn look_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LookRow> {
    let pictures = json_column::<Vec<Picture>>(r, 3)?;
    Ok(LookRow { agent: r.get(0)?, cwd: r.get(1)?, at: r.get(2)?, pictures })
}

impl Store {
    /// The input of the last `look` since `since_ms` that showed pages to someone who worked on
    /// `task`: how to build and serve the project, and to get where the pages are.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn last_look_of(&self, task: &str, since_ms: i64) -> Result<Option<Value>, StoreError> {
        // An agent's checkout is `agents/<agent>/<task>`; the gate's are not named after tasks.
        let checkout = format!("agents/%/{task}");
        self.db
            .read(move |c| {
                query_one(
                    c,
                    LAST_LOOK_OF,
                    params![since_ms, checkout],
                    |r| json_column(r, 0),
                    "find a task's last look",
                )
            })
            .await
    }

    /// The looks since `since_ms` that showed pages to agents of the run, the latest first and at
    /// most `limit`.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn looks_that_showed(
        &self,
        run_id: i64,
        since_ms: i64,
        limit: u32,
    ) -> Result<Vec<ShownLook>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    LOOKS_THAT_SHOWED,
                    params![since_ms, run_id, limit],
                    |r| {
                        let opened: Option<String> = r.get(2)?;
                        let opened = opened.and_then(|o| serde_json::from_str(&o).ok());
                        let found: Option<Value> =
                            r.get::<_, Option<String>>(3)?.and_then(|f| serde_json::from_str(&f).ok());
                        let turned_away = found.as_ref().map(turned_away).unwrap_or_default();
                        Ok(ShownLook { input: json_column(r, 0)?, cwd: r.get(1)?, opened, turned_away })
                    },
                    ("prepare the looks", "list the looks that showed pages"),
                )
            })
            .await
    }

    /// The latest looks of the run's agents that showed something, the newest first and at most
    /// `limit`, among its `among` latest looks: those that showed nothing do not make it read on.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn newest_looks(&self, run_id: i64, among: u32, limit: u32) -> Result<Vec<LookRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    NEWEST_LOOKS,
                    params![run_id, among, limit],
                    look_from_row,
                    ("prepare the newest looks", "list the newest looks"),
                )
            })
            .await
    }

    /// The looks with pictures since `since_ms` that `by` took in checkouts whose path begins with
    /// `folder`, the newest first and at most `limit`, among its `among` latest looks there.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn looks_in(
        &self,
        (by, folder): (&str, &str),
        since_ms: i64,
        among: u32,
        limit: u32,
    ) -> Result<Vec<LookRow>, StoreError> {
        let (by, folder) = (by.to_owned(), folder.to_owned());
        self.db
            .read(move |c| {
                query_all(
                    c,
                    LOOKS_IN,
                    params![by, folder, since_ms, among, limit],
                    look_from_row,
                    ("prepare the looks in a folder", "list the looks in a folder"),
                )
            })
            .await
    }
}
