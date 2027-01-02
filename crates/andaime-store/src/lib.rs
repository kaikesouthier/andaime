//! The controller's state: workers, enrollment tokens, execs, events, runs, and the rows the
//! panel shows. SQLite in one file (`andaime.db`).
//!
//! Everything the controller knows lives here, so it can restart at any time and pick up from
//! the rows. Only this crate knows SQL: callers see typed methods, grouped by area in the
//! modules below. Writes go through one writer thread with group commit; reads run in parallel
//! (see `db`).

mod agents;
mod audit;
mod checkpoint;
mod claims;
mod db;
mod dispatch;
mod egress;
mod events;
mod execs;
mod forget;
mod gate_cache;
mod gating;
mod in_use;
mod invitations;
pub mod lease;
mod members;
mod meta;
mod meter;
mod oversight;
mod projects;
mod prune;
mod query;
mod runs;
mod schema;
mod sessions;
mod skills;
mod tasks;
mod tokens;
mod usage;
mod users;
mod views;
mod workers;

pub use agents::{
    AgentRow, AgentsOn, BadTurnCount, NewAgent, OutOfTurns, POOL_RETIRED_REASON, SessionRows, SessionTail,
};
pub use audit::{AuditFilter, AuditRow, MAX_AUDIT_DETAIL, NewAudit};
pub use claims::{ClaimRow, ClaimUpsert, DispatchOutcome};
pub use desk::{
    AgentFact, AttentionFacts, CardAnswer, CardAttribution, CardKind, CardRow, CardState, MAX_OPEN_CARDS, Matter,
    NewCard,
};
pub use dispatch::{NewNote, NoteRow, NotesFor};
pub use egress::{BlockedRow, BlockedWindow, MAX_BLOCKED_ROWS, NewBlocked};
pub use events::{EventRow, NewEvent};
pub use execs::{Abandoned, ExecRow, LookRow, NewExec, OTHER_CALL, SessionCall, ShownLook, turned_away, valid_exec_id};
pub use forget::DeletedProject;
pub use gate_attempts::{AttemptCarry, AttemptEnd, AttemptState, AttemptTimings, GateAttemptRow};
pub use gate_batches::{
    BatchBinding, BatchLeftOut, BatchMemberBinding, BatchState, BatchTimings, GateBatchEntryRow, GateBatchRow,
    NewGateBatchEntry,
};
pub use gate_cache::{CheckCacheEntry, CheckKey, EnvIdentity, GATE_CACHE_SCHEMA, GATE_CACHE_TTL_MS};
pub use gating::GateProgress;
pub use invitations::{InvitationOutcome, InvitationRow, NewInvitation};
pub use lease::{
    Lease, LeaseClaim, LeasePolicy, Scope, hard_conflict, leases_overlap, literal_prefix, merge_risk, valid_entry,
};
pub use members::MemberRow;
pub use outcomes::{
    APPROVAL, NewProofRun, OutcomeData, OutcomeRow, OutcomeState, OutcomeStep, OwnerLook, ProofNow, ProofResult,
    ProofRunRow,
};
pub use oversight::{RecentTurns, TurnRow};
pub use projects::{NewProject, PROJECT_SEPARATOR, ProjectRow};
pub use prune::Pruned;
pub use runs::{AgentCount, MainTest, ReviewRow, RunEnd, RunRow, TaskTally, TestSample};
pub use schema::SCHEMA_VERSION;
pub use sessions::{NewSession, SessionPrincipal, SessionRow};
pub use skills::{SKILL_TASKS, SkillCount, SkillTask, SkillUse};
pub use states::{
    AgentOrigin, AgentState, AuditActorKind, AuditOutcome, ExecState, GateState, GlobalRole, Level, ProjectRole,
    ProjectState, TaskState, UserStatus, WorkerState,
};
pub use tasks::{
    AdmissionPolicy, AmendProblem, BatchOptions, DoneTestCheck, FOR_LOOKS, FOR_OUTCOMES, FOR_PAGES, FOR_PLAN,
    FailureClass, FailureInfo, FinishOutcome, FinishTo, GateCheck, GateRow, HelperLimits, HelperTotals, LeaseChange,
    LeaseMode, LeasePatch, LeaseProblem, LeaseRelease, MAX_HELPER_DEPTH, NewTask, Preflight, PreflightState,
    RecoveryAction, RecoveryLimits, RetireProblem, TaskAmend, TaskData, TaskProblem, TaskRow, TestCounts,
    check_done_test, python_misplaced_block,
};
pub use tokens::{EnrollOutcome, Enrollment, NewToken, TokenProblem, TokenRow};
pub use usage::{KeyUsageRow, MAX_REQUEST_TOKENS, ProjectUsageRow, RoleUsageRow, UsageRow};
pub use users::{NewPassword, NewUser, PasswordRow, UserPatch, UserRow};
pub use views::{EndedAttempt, NoteView};
pub use workers::{REVOKED_EXEC_REASON, RenewProblem, WorkerRow};

use db::Db;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Everything that can go wrong in the store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {what}: {source}")]
    Sqlite { what: &'static str, source: rusqlite::Error },
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error("the database has schema version {found}, newer than this build supports ({supported}): upgrade andaime")]
    NewerSchema { found: u32, supported: u32 },
    #[error("migrating the schema to version {to}: {source}")]
    Migrate { to: u32, source: rusqlite::Error },
    /// The transaction this write was part of failed to begin or commit.
    #[error("the write was not committed: {0}")]
    Batch(Arc<str>),
    #[error("the worker's certificate could not be issued: {0}")]
    Sign(String),
    #[error("{0} could not be encoded as JSON")]
    Encode(&'static str),
    #[error("the store is closed")]
    Closed,
    #[error("a store read task failed")]
    ReadTask,
    #[error("the commit changes files outside this task's file lease: {files}")]
    LeaseOutside { files: String },
    #[error("there is no worker {0}")]
    NoSuchWorker(String),
    #[error("worker {0} was revoked")]
    WorkerRevoked(String),
    #[error("{0}")]
    Refused(&'static str),
}

/// Adds what was being done to a rusqlite error.
trait Sql<T> {
    fn ctx(self, what: &'static str) -> Result<T, StoreError>;
}

impl<T> Sql<T> for rusqlite::Result<T> {
    fn ctx(self, what: &'static str) -> Result<T, StoreError> {
        self.map_err(|source| StoreError::Sqlite { what, source })
    }
}

/// Wall-clock milliseconds since the Unix epoch: what the store records and the panel shows.
/// Intervals and deadlines use `tokio::time` instead.
#[must_use]
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// SHA-256 hex, for secrets kept only as hashes (token secrets, session cookies).
#[must_use]
pub fn hash_secret(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// Compares two strings in time that depends only on their length.
fn eq_constant_time(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn ms(d: std::time::Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// A JSON column, parsed; bad JSON is an error, never silently replaced.
fn json_column<T: serde::de::DeserializeOwned>(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<T> {
    let text: String = row.get(idx)?;
    serde_json::from_str(&text)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e)))
}

/// Defines a fieldless enum stored as text, with `as_str`, `FromStr`, `Display` and the
/// rusqlite and serde conversions. The text must be the snake_case of the variant.
macro_rules! text_enum {
    ($(#[$meta:meta])* pub enum $name:ident { $($(#[$vmeta:meta])* $variant:ident = $text:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($(#[$vmeta])* $variant,)+ }

        impl $name {
            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text,)+ }
            }
        }

        impl std::str::FromStr for $name {
            type Err = UnknownValue;
            fn from_str(s: &str) -> Result<Self, UnknownValue> {
                match s { $($text => Ok(Self::$variant),)+ _ => Err(UnknownValue(s.to_owned())) }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl rusqlite::types::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(self.as_str().into())
            }
        }

        impl rusqlite::types::FromSql for $name {
            fn column_result(v: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
                v.as_str()?.parse().map_err(|e| rusqlite::types::FromSqlError::Other(Box::new(e)))
            }
        }
    };
}

// After `text_enum!`, which it uses for its own values.
mod desk;
mod gate_attempts;
mod gate_batches;
mod outcomes;
mod states;

/// A stored text that names no known value.
#[derive(Debug, thiserror::Error)]
#[error("unknown value `{0}`")]
pub struct UnknownValue(String);

/// How durably the store makes a committed write before answering its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durability {
    /// `synchronous = FULL` (the default): a write that was answered survives power loss.
    Full,
    /// `synchronous = NORMAL`: WAL mode still recovers after a process crash, but a power loss
    /// can drop the last committed transactions. Faster for bulk work that can be redone.
    Normal,
}

/// A handle to the store. Cheap to clone; every clone shares the same connections.
#[derive(Clone)]
pub struct Store {
    db: Arc<Db>,
    /// The run this handle works for: see [`Store::for_run`].
    run: Option<i64>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    /// Opens (or creates) the database at `path`, owner-only, and migrates it.
    ///
    /// # Errors
    /// The file cannot be created or opened, or its schema is newer than this build.
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with_durability(path, Durability::Full).await
    }

    /// Opens (or creates) the database at `path`, owner-only, and migrates it, choosing how
    /// durably each committed write is made before its caller is answered. [`Store::open`] uses
    /// [`Durability::Full`]; [`Durability::Normal`] is an explicit opt-in.
    ///
    /// # Errors
    /// The file cannot be created or opened, or its schema is newer than this build.
    pub async fn open_with_durability(path: &Path, durability: Durability) -> Result<Self, StoreError> {
        let path = path.to_path_buf();
        let db = tokio::task::spawn_blocking(move || Db::open_with_durability(&path, durability))
            .await
            .map_err(|_| StoreError::ReadTask)??;
        Ok(Self { db: Arc::new(db), run: None })
    }

    /// The same store in the hands of one run (`None`: of the whole controller). The events and
    /// calls recorded through it are that run's, and the lists and counts of events and calls read
    /// through it hold that run's and those of no run, which are about the whole controller. So a
    /// run's part need not say, and cannot forget, whose its news is. Everything else is the same.
    #[must_use]
    pub fn for_run(&self, run: impl Into<Option<i64>>) -> Self {
        Self { db: Arc::clone(&self.db), run: run.into() }
    }

    /// What narrows a count or a list of `events` or `execs` to what this handle sees, to go after
    /// another condition.
    pub(crate) fn whose(&self) -> String {
        self.run.map_or_else(String::new, |run| format!(" AND (run_id = {run} OR run_id IS NULL)"))
    }

    /// Stops the writer after the writes already queued, and waits for it. Later writes fail
    /// with [`StoreError::Closed`]; reads still work.
    pub async fn close(&self) {
        let db = Arc::clone(&self.db);
        if tokio::task::spawn_blocking(move || db.close()).await.is_err() {
            tracing::error!("closing the store failed");
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::Store;

    pub(crate) async fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        (dir, s)
    }
}

#[cfg(test)]
mod tests;
