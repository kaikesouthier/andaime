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
mod invitations;
pub mod lease;
mod members;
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
pub use execs::{Abandoned, ExecRow, LookRow, NewExec, OTHER_CALL, SessionCall, ShownLook, valid_exec_id};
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
pub use tasks::{
    AdmissionPolicy, AmendProblem, BatchOptions, DoneTestCheck, FOR_LOOKS, FOR_OUTCOMES, FOR_PAGES, FOR_PLAN,
    FailureClass, FailureInfo, FinishOutcome, FinishTo, GateCheck, GateRow, HelperLimits, LeaseChange, LeaseMode,
    LeasePatch, LeaseProblem, LeaseRelease, MAX_HELPER_DEPTH, NewTask, Preflight, PreflightState, RecoveryAction,
    RecoveryLimits, RetireProblem, TaskAmend, TaskData, TaskProblem, TaskRow, TestCounts, check_done_test,
    python_misplaced_block,
};
pub use tokens::{EnrollOutcome, Enrollment, NewToken, TokenProblem, TokenRow};
pub use usage::{MAX_REQUEST_TOKENS, ProjectUsageRow, RoleUsageRow, UsageRow};
pub use users::{NewUser, PasswordRow, UserPatch, UserRow};
pub use views::{EndedAttempt, NoteView};
pub use workers::{RenewProblem, WorkerRow};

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

/// A stored text that names no known value.
#[derive(Debug, thiserror::Error)]
#[error("unknown value `{0}`")]
pub struct UnknownValue(String);

text_enum! {
    /// Where a worker stands, as the controller last saw it.
    pub enum WorkerState {
        Online = "online",
        Offline = "offline",
        /// Finishing what it runs, taking nothing new.
        Draining = "draining",
        /// Drained: nothing runs and it takes nothing new.
        Drained = "drained",
    }
}

text_enum! {
    /// An exec's progress. `Queued` and `Sent` are open: the controller re-sends them after
    /// the worker reconnects.
    pub enum ExecState {
        Queued = "queued",
        Sent = "sent",
        Done = "done",
        /// Finished with an error output.
        Failed = "failed",
    }
}

text_enum! {
    /// What an agent is doing, as the panel shows it.
    pub enum AgentState {
        /// Has no work.
        Idle = "idle",
        /// Waiting for an API stream.
        Queued = "queued",
        /// A model is answering it.
        Thinking = "thinking",
        /// Its tool call is running.
        Tool = "tool",
        /// Paused by the owner, the watchdogs, the overseer, or the recovery ladder.
        Paused = "paused",
        /// Stopped by the owner: it takes no work until resumed.
        Stopped = "stopped",
    }
}

text_enum! {
    /// Who may retire an agent row. `Configured` is the configured floor (and every row from
    /// before the column existed), `Extra` is created or re-activated by the dynamic pool and
    /// may be retired when idle, `Owner` is created from the panel and never retired by the pool.
    pub enum AgentOrigin {
        Configured = "configured",
        Extra = "extra",
        Owner = "owner",
    }
}

text_enum! {
    /// Where a task stands in the graph.
    pub enum TaskState {
        /// A task it depends on is not merged yet.
        Waiting = "waiting",
        Ready = "ready",
        Running = "running",
        /// Finished by its owner and in the merge gate.
        Gate = "gate",
        /// The gate refused it; it goes back to its owner.
        SentBack = "sent_back",
        /// Held by the owner or the overseer.
        Paused = "paused",
        Merged = "merged",
        /// Split: the tasks a re-plan added in its place do its work, and its dependents wait
        /// on them. Nothing waits on it and nobody takes it.
        Replaced = "replaced",
    }
}

impl TaskState {
    /// Whether the task is still open work: anything but merged (a research task's notes end it
    /// merged too) or replaced by the tasks a split added. Held, paused, sent-back and gate
    /// tasks are open. A run is done only when no task is open.
    #[must_use]
    pub fn is_open(self) -> bool {
        !matches!(self, Self::Merged | Self::Replaced)
    }
}

text_enum! {
    /// A merge gate entry's progress.
    pub enum GateState {
        Queued = "queued",
        Checking = "checking",
        Merged = "merged",
        SentBack = "sent_back",
    }
}

text_enum! {
    /// How much an event matters, from the panel's point of view.
    pub enum Level {
        Info = "info",
        Note = "note",
        Warn = "warn",
        Bad = "bad",
    }
}

text_enum! {
    /// A registered project's lifecycle state.
    pub enum ProjectState {
        Active = "active",
        Paused = "paused",
        Archived = "archived",
    }
}

text_enum! {
    /// A user's controller-wide role.
    pub enum GlobalRole {
        Admin = "admin",
        Auditor = "auditor",
        Member = "member",
    }
}

text_enum! {
    /// A user account's status.
    pub enum UserStatus {
        Active = "active",
        Invited = "invited",
        Disabled = "disabled",
    }
}

text_enum! {
    /// A user's role inside one project.
    pub enum ProjectRole {
        Owner = "owner",
        Operator = "operator",
        Developer = "developer",
        Viewer = "viewer",
        Auditor = "auditor",
    }
}

text_enum! {
    /// What kind of principal performed an audited action.
    pub enum AuditActorKind {
        User = "user",
        System = "system",
        Anonymous = "anonymous",
    }
}

text_enum! {
    /// How an audited action ended.
    pub enum AuditOutcome {
        Ok = "ok",
        Denied = "denied",
        Failed = "failed",
    }
}

impl GlobalRole {
    pub const ALL: [Self; 3] = [Self::Admin, Self::Auditor, Self::Member];
}

impl ProjectRole {
    pub const ALL: [Self; 5] = [Self::Owner, Self::Operator, Self::Developer, Self::Viewer, Self::Auditor];
}

#[allow(clippy::derivable_impls)]
impl Default for AuditActorKind {
    fn default() -> Self {
        Self::System
    }
}

#[allow(clippy::derivable_impls)]
impl Default for AuditOutcome {
    fn default() -> Self {
        Self::Ok
    }
}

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

    /// A value from the `meta` table.
    ///
    /// # Errors
    /// The read failed.
    pub async fn meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        let key = key.to_owned();
        self.db
            .read(move |c| {
                crate::query::query_one(c, "SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0), "read meta")
            })
            .await
    }

    /// Sets a value in the `meta` table.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        let (key, value) = (key.to_owned(), value.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    [key, value],
                )
                .ctx("write meta")
                .map(drop)
            })
            .await
    }

    /// Sets `key` in the `meta` table only when it is absent; returns whether it wrote. A
    /// one-shot marker: concurrent callers get `true` for exactly one of them.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_meta_once(&self, key: &str, value: &str) -> Result<bool, StoreError> {
        let (key, value) = (key.to_owned(), value.to_owned());
        self.db
            .write(move |c| {
                let n = c
                    .execute("INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)", [key, value])
                    .ctx("mark meta once")?;
                Ok(n == 1)
            })
            .await
    }

    /// Replaces a value in the `meta` table with what `edit` makes of it, in one step: of two
    /// writers, neither loses what the other wrote. An `edit` that returns `None` changes nothing.
    ///
    /// # Errors
    /// The write failed.
    pub async fn edit_meta(
        &self,
        key: &str,
        edit: impl FnOnce(Option<String>) -> Option<String> + Send + 'static,
    ) -> Result<(), StoreError> {
        let key = key.to_owned();
        self.db
            .write(move |c| {
                let old = crate::query::query_one(
                    c,
                    "SELECT value FROM meta WHERE key = ?1",
                    [&key],
                    |r| r.get(0),
                    "read meta",
                )?;
                let Some(new) = edit(old) else { return Ok(()) };
                c.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    [key, new],
                )
                .ctx("write meta")
                .map(drop)
            })
            .await
    }

    /// Takes a value out of the `meta` table: it is gone afterwards, and no other caller gets it.
    ///
    /// # Errors
    /// The write failed.
    pub async fn take_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        let key = key.to_owned();
        self.db
            .write(move |c| {
                crate::query::query_one(
                    c,
                    "DELETE FROM meta WHERE key = ?1 RETURNING value",
                    [key],
                    |r| r.get(0),
                    "take meta",
                )
            })
            .await
    }

    /// Every `(key, value)` in `meta` whose key starts with `prefix`, in key order.
    ///
    /// # Errors
    /// The read failed.
    pub async fn meta_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, StoreError> {
        let prefix = prefix.to_owned();
        self.db
            .read(move |c| {
                crate::query::query_all(
                    c,
                    "SELECT key, value FROM meta WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key",
                    [prefix],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare meta prefix", "list meta by prefix"),
                )
            })
            .await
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
mod tests {
    use super::*;
    use testing::store;

    #[tokio::test]
    async fn meta_survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("andaime.db");
        {
            let s = Store::open(&path).await.unwrap();
            s.set_meta("k", "v").await.unwrap();
            s.set_meta("k", "w").await.unwrap();
            s.close().await;
        }
        let s = Store::open(&path).await.unwrap();
        assert_eq!(s.meta("k").await.unwrap().as_deref(), Some("w"));
        assert_eq!(s.meta("other").await.unwrap(), None);
    }

    #[tokio::test]
    async fn writes_after_close_fail_and_reads_still_work() {
        let (_d, s) = store().await;
        s.set_meta("k", "v").await.unwrap();
        s.close().await;
        assert!(matches!(s.set_meta("k", "w").await, Err(StoreError::Closed)));
        assert_eq!(s.meta("k").await.unwrap().as_deref(), Some("v"));
    }

    #[tokio::test]
    async fn many_concurrent_writes_all_commit() {
        let (_d, s) = store().await;
        let writes: Vec<_> = (0..500)
            .map(|i| {
                let s = s.clone();
                tokio::spawn(async move { s.set_meta(&format!("k{i}"), &i.to_string()).await })
            })
            .collect();
        for w in writes {
            w.await.unwrap().unwrap();
        }
        for i in [0, 250, 499] {
            assert_eq!(s.meta(&format!("k{i}")).await.unwrap(), Some(i.to_string()));
        }
    }

    #[tokio::test]
    async fn a_failing_write_does_not_spoil_its_batch() {
        let (_d, s) = store().await;
        let bad = s.db.write(|c| {
            c.execute("INSERT INTO meta (key, value) VALUES ('a', '1')", []).ctx("insert")?;
            c.execute("INSERT INTO nowhere VALUES (1)", []).ctx("insert into a missing table").map(drop)
        });
        let (bad, good) = tokio::join!(bad, s.set_meta("b", "2"));
        assert!(matches!(bad, Err(StoreError::Sqlite { what: "insert into a missing table", .. })));
        good.unwrap();
        assert_eq!(s.meta("a").await.unwrap(), None, "the failed job is rolled back as a whole");
        assert_eq!(s.meta("b").await.unwrap().as_deref(), Some("2"));
    }

    #[test]
    fn text_enums_round_trip_through_text_and_serde() {
        for state in [ExecState::Queued, ExecState::Sent, ExecState::Done, ExecState::Failed] {
            assert_eq!(state.as_str().parse::<ExecState>().unwrap(), state);
            assert_eq!(serde_json::to_value(state).unwrap(), state.as_str());
        }
        for state in [WorkerState::Online, WorkerState::Offline, WorkerState::Draining, WorkerState::Drained] {
            assert_eq!(serde_json::to_value(state).unwrap(), state.as_str());
        }
        for origin in [AgentOrigin::Configured, AgentOrigin::Extra, AgentOrigin::Owner] {
            assert_eq!(origin.as_str().parse::<AgentOrigin>().unwrap(), origin);
            assert_eq!(serde_json::to_value(origin).unwrap(), origin.as_str());
        }
        assert!("nope".parse::<Level>().is_err());
        assert!("pool".parse::<AgentOrigin>().is_err());
    }

    #[test]
    fn role_and_audit_enums_round_trip_and_reject_unknown_text() {
        for role in GlobalRole::ALL {
            assert_eq!(role.as_str().parse::<GlobalRole>().unwrap(), role);
            assert_eq!(serde_json::to_value(role).unwrap(), role.as_str());
        }
        for role in ProjectRole::ALL {
            assert_eq!(role.as_str().parse::<ProjectRole>().unwrap(), role);
            assert_eq!(serde_json::to_value(role).unwrap(), role.as_str());
        }
        for state in [ProjectState::Active, ProjectState::Paused, ProjectState::Archived] {
            assert_eq!(state.as_str().parse::<ProjectState>().unwrap(), state);
        }
        for status in [UserStatus::Active, UserStatus::Invited, UserStatus::Disabled] {
            assert_eq!(status.as_str().parse::<UserStatus>().unwrap(), status);
        }
        for kind in [AuditActorKind::User, AuditActorKind::System, AuditActorKind::Anonymous] {
            assert_eq!(kind.as_str().parse::<AuditActorKind>().unwrap(), kind);
        }
        for outcome in [AuditOutcome::Ok, AuditOutcome::Denied, AuditOutcome::Failed] {
            assert_eq!(outcome.as_str().parse::<AuditOutcome>().unwrap(), outcome);
        }
        assert!("superuser".parse::<GlobalRole>().is_err());
        assert!("maintainer".parse::<ProjectRole>().is_err());
    }

    #[test]
    fn constant_time_equality_is_equality() {
        assert!(eq_constant_time("abc", "abc"));
        assert!(!eq_constant_time("abc", "abd"));
        assert!(!eq_constant_time("abc", "abcd"));
    }
}
