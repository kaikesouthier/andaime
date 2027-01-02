//! What an agent's session has called.

use super::packed;
use crate::query::query_all;
use crate::{Store, StoreError};
use rusqlite::params;
use serde::Deserialize;
use serde_json::Value;

/// A finished call of an agent's session, without what it printed.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionCall {
    pub tool: String,
    pub input: Value,
    /// It did what it was asked.
    pub ok: bool,
    /// The output's metadata; null when it has none.
    pub metadata: Value,
}

/// What [`SessionCall`] takes of an output.
#[derive(Default, Deserialize)]
struct Details {
    #[serde(default)]
    metadata: Value,
}

// The `+` keeps the index of the states out: with it SQLite reads every finished call of the file, which
// took seconds each time, instead of the few whose ids are in the range.
pub(super) const SESSION_CALLS: &str = "SELECT tool, input, state = 'done', output FROM execs
     WHERE id >= ?1 AND id < ?2 AND +state IN ('done', 'failed') AND tool IN (SELECT value FROM json_each(?3))
     ORDER BY created_at, rowid";

pub(super) const FILES_READ: &str = "SELECT DISTINCT json_extract(input, '$.path') AS file FROM execs
     WHERE id > ?1 AND id < ?2 AND tool = 'read' AND +state = 'done' AND file IS NOT NULL ORDER BY file";

impl Store {
    /// The finished calls one session of `agent` made with any of `tools`, oldest first. An
    /// agent's calls are named `<agent>.<session>.<turn>.<n>`, so this reads only that session.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn session_calls(
        &self,
        agent: &str,
        session: u32,
        tools: &'static [&'static str],
    ) -> Result<Vec<SessionCall>, StoreError> {
        // `/` is the character after `.`: every id that starts with the prefix is in between.
        let (from, to) = (format!("{agent}.{session}."), format!("{agent}.{session}/"));
        let tools = serde_json::to_string(tools).map_err(|_| StoreError::Encode("tool names"))?;
        self.db
            .read(move |c| {
                query_all(
                    c,
                    SESSION_CALLS,
                    [from, to, tools],
                    |r| {
                        Ok(SessionCall {
                            tool: r.get(0)?,
                            input: packed::json(r, 1)?.unwrap_or_default(),
                            ok: r.get(2)?,
                            metadata: packed::json::<Details>(r, 3)?.unwrap_or_default().metadata,
                        })
                    },
                    ("prepare a session's calls", "list a session's calls"),
                )
            })
            .await
    }

    /// The files that the calls whose ids begin with `ids` and a dot read, by name.
    ///
    /// # Errors
    /// The read failed.
    pub async fn files_read(&self, ids: &str) -> Result<Vec<String>, StoreError> {
        // The dot and the character after it: the whole range is read from the index of the ids.
        let (from, to) = (format!("{ids}."), format!("{ids}/"));
        self.db
            .read(move |c| {
                query_all(
                    c,
                    FILES_READ,
                    params![from, to],
                    |r| r.get(0),
                    ("prepare the files read", "list the files read"),
                )
            })
            .await
    }
}
