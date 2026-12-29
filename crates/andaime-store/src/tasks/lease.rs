//! The files a task may write, while it runs: made narrower, given back, read anew.

use super::{LeaseMode, TaskData, encode};
use crate::lease::{LeasePolicy, Scope, valid_entry};
use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, TaskState, now_ms};
use rusqlite::params;

/// A monotonic lease edit: each list replaces the current one only with a subset of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeasePatch {
    /// Replacement list, a subset of the current `files`.
    pub files: Option<Vec<String>>,
    /// Replacement list, a subset of the current `exclusive`.
    pub exclusive: Option<Vec<String>>,
    /// Replacement list, a subset of the current `reads`.
    pub reads: Option<Vec<String>>,
}

/// Scopes to remove from a task's lease, by exact entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeaseRelease {
    pub files: Vec<String>,
    pub exclusive: Vec<String>,
    pub reads: Vec<String>,
}

/// The lease after a successful `narrow_lease` or `release_lease`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseChange {
    pub lease_rev: u64,
    pub files: Vec<String>,
    pub exclusive: Vec<String>,
    pub reads: Vec<String>,
}

/// Why a lease edit was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LeaseProblem {
    #[error("there is no task {0} in this run")]
    NotFound(String),
    #[error("task {task} is {state}")]
    State { task: String, state: String },
    #[error("task {task} is at lease revision {current}, not {given}")]
    StaleRev { task: String, given: u64, current: u64 },
    #[error("`{entry}` is not inside the task's current {field} ({current})")]
    NotSubset { field: String, entry: String, current: String },
    #[error("`{entry}` is not in the task's {field}")]
    NotPresent { field: String, entry: String },
    #[error("releasing the last entry of `files` would turn a build task's lease into any file")]
    WouldWiden,
    #[error("`{entry}` is not a valid {field} entry: {why}")]
    InvalidEntry { field: String, entry: String, why: String },
    #[error("nothing to change: give at least one of files, exclusive or reads")]
    Empty,
}

/// Copies the lease fields of the stored row over an incoming snapshot, so lease edits made
/// while a commit or dispatch was in flight are never overwritten. Everything else stays from
/// `incoming`.
pub(super) fn merge_lease_fields(stored: &TaskData, incoming: &mut TaskData) {
    incoming.files.clone_from(&stored.files);
    incoming.reads.clone_from(&stored.reads);
    incoming.exclusive.clone_from(&stored.exclusive);
    incoming.lease_mode = stored.lease_mode;
    incoming.lease_rev = stored.lease_rev;
    incoming.base_sha.clone_from(&stored.base_sha);
}

/// How a task's hard footprint reads in a helper refusal: its `files` plus `exclusive` scopes,
/// or `any file` for a non-research task with no `files`.
pub(super) fn lease_text(kind: &str, data: &TaskData) -> String {
    let mut parts = data.files.clone();
    parts.extend(data.exclusive.iter().cloned());
    if parts.is_empty() {
        if kind == "research" { "no files".to_owned() } else { "any file".to_owned() }
    } else {
        parts.join(", ")
    }
}

type LeaseRow = (String, i64, TaskState, String);

pub(super) fn read_lease_row(c: &rusqlite::Connection, id: &str) -> Result<Option<LeaseRow>, StoreError> {
    query_one(
        c,
        "SELECT kind, run_id, state, data FROM tasks WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        "read a task's lease",
    )
}

/// States in which a task's lease scopes may still be narrowed or released. A task in the
/// merge gate holds its merge reservation until it merges or is sent back.
fn lease_editable(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::Ready | TaskState::Waiting | TaskState::Running | TaskState::SentBack | TaskState::Paused
    )
}

fn check_narrow(field: &str, old: &[String], new: &[String], kind: &str) -> Result<(), LeaseProblem> {
    for entry in new {
        valid_entry(field, entry).map_err(|why| LeaseProblem::InvalidEntry {
            field: field.to_owned(),
            entry: entry.clone(),
            why,
        })?;
    }
    if field == "files" {
        if new.is_empty() {
            if old.is_empty() || kind == "research" {
                return Ok(());
            }
            return Err(LeaseProblem::WouldWiden);
        }
        if old.is_empty() {
            // A non-research task with no `files` has the universal `Any` scope, so any concrete
            // list is a subset. A research task with no `files` has no write scope at all.
            if kind == "research" {
                return Err(LeaseProblem::NotSubset {
                    field: field.to_owned(),
                    entry: new.first().cloned().unwrap_or_default(),
                    current: String::new(),
                });
            }
            return Ok(());
        }
    } else if new.is_empty() {
        return Ok(());
    }
    for entry in new {
        let scope = Scope::of(entry);
        if !old.iter().any(|existing| scope.subset_of(&Scope::of(existing))) {
            return Err(LeaseProblem::NotSubset {
                field: field.to_owned(),
                entry: entry.clone(),
                current: old.join(", "),
            });
        }
    }
    Ok(())
}

fn write_lease(
    c: &rusqlite::Connection,
    id: &str,
    kind: &str,
    data: &mut TaskData,
    policy: LeasePolicy,
) -> Result<Result<LeaseChange, LeaseProblem>, StoreError> {
    data.lease_rev = data.lease_rev.saturating_add(1);
    let encoded = encode(data)?;
    let now = now_ms();
    c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now])
        .ctx("update a task's lease")?;
    crate::claims::refresh_active(c, id, data, kind, policy)?;
    Ok(Ok(LeaseChange {
        lease_rev: data.lease_rev,
        files: data.files.clone(),
        exclusive: data.exclusive.clone(),
        reads: data.reads.clone(),
    }))
}

impl Store {
    /// One-shot migration for a run started under `lease_model = "optimistic"`: every
    /// non-terminal, non-research task still stored as `serial` becomes `optimistic` and has its
    /// `lease_rev` bumped (so planner/overseer compare-and-set tokens go stale). `files` is left
    /// untouched: it becomes write intent. The `lease_migration.<run_id>` marker is written in
    /// the same transaction, so a crash can neither rerun the conversion nor convert a task
    /// later created explicitly `serial`. Returns the migrated ids, or `None` when the marker
    /// was already present (the migration ran in an earlier start).
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn migrate_leases_to_optimistic(&self, run_id: i64) -> Result<Option<Vec<String>>, StoreError> {
        self.db
            .write(move |c| {
                let marker = format!("lease_migration.{run_id}");
                let seen = query_one(
                    c,
                    "SELECT value FROM meta WHERE key = ?1",
                    [&marker],
                    |r| r.get::<_, String>(0),
                    "read the lease migration marker",
                )?;
                if seen.is_some() {
                    return Ok(None);
                }
                let rows: Vec<(String, String, String)> = query_all(
                    c,
                    "SELECT id, kind, data FROM tasks
                     WHERE run_id = ?1 AND kind <> 'research'
                       AND state IN ('ready', 'waiting', 'running', 'sent_back', 'paused', 'gate')
                     ORDER BY seq",
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    ("prepare tasks to migrate", "list tasks to migrate"),
                )?;
                let now = now_ms();
                let mut migrated = Vec::new();
                for (id, kind, raw) in rows {
                    let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                    if data.lease_mode != LeaseMode::Serial {
                        continue;
                    }
                    data.lease_mode = LeaseMode::Optimistic;
                    data.lease_rev = data.lease_rev.saturating_add(1);
                    let encoded = encode(&data)?;
                    c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now])
                        .ctx("migrate a task's lease")?;
                    crate::claims::refresh_active(c, &id, &data, &kind, LeasePolicy::Optimistic)?;
                    migrated.push(id);
                }
                c.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, 'optimistic')
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    [&marker],
                )
                .ctx("write the lease migration marker")?;
                Ok(Some(migrated))
            })
            .await
    }

    /// Narrows one task's declared scopes monotonically: each replacement list must be a subset
    /// of the current list, checked with the shared lease algebra under compare-and-set on
    /// `lease_rev`. Allowed while the task is `ready`, `waiting`, `running`, `sent_back` or
    /// `paused`; a task in the merge gate, merged or replaced holds its lease.
    ///
    /// # Errors
    /// The write failed. A refused edit is `Ok(Err(LeaseProblem))` with nothing written.
    pub async fn narrow_lease(
        &self,
        run_id: i64,
        id: &str,
        expected_rev: u64,
        patch: &LeasePatch,
        policy: LeasePolicy,
    ) -> Result<Result<LeaseChange, LeaseProblem>, StoreError> {
        let (id, patch) = (id.to_owned(), patch.clone());
        self.db
            .write(move |c| {
                let Some((kind, task_run, state, raw)) = read_lease_row(c, &id)? else {
                    return Ok(Err(LeaseProblem::NotFound(id)));
                };
                if task_run != run_id {
                    return Ok(Err(LeaseProblem::NotFound(id)));
                }
                if !lease_editable(state) {
                    return Ok(Err(LeaseProblem::State { task: id, state: state.as_str().to_owned() }));
                }
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                if data.lease_rev != expected_rev {
                    return Ok(Err(LeaseProblem::StaleRev { task: id, given: expected_rev, current: data.lease_rev }));
                }
                if patch.files.is_none() && patch.exclusive.is_none() && patch.reads.is_none() {
                    return Ok(Err(LeaseProblem::Empty));
                }
                if let Some(new) = &patch.files
                    && let Err(problem) = check_narrow("files", &data.files, new, &kind)
                {
                    return Ok(Err(problem));
                }
                if let Some(new) = &patch.exclusive
                    && let Err(problem) = check_narrow("exclusive", &data.exclusive, new, &kind)
                {
                    return Ok(Err(problem));
                }
                if let Some(new) = &patch.reads
                    && let Err(problem) = check_narrow("reads", &data.reads, new, &kind)
                {
                    return Ok(Err(problem));
                }
                if let Some(new) = &patch.files {
                    data.files.clone_from(new);
                }
                if let Some(new) = &patch.exclusive {
                    data.exclusive.clone_from(new);
                }
                if let Some(new) = &patch.reads {
                    data.reads.clone_from(new);
                }
                write_lease(c, &id, &kind, &mut data, policy)
            })
            .await
    }

    /// Releases declared scopes by exact entry: each named entry must be present in the
    /// matching list and is removed. A build task must keep at least one `files` entry (an
    /// empty build list would become the universal any-file lease).
    ///
    /// # Errors
    /// The write failed. A refused edit is `Ok(Err(LeaseProblem))` with nothing written.
    pub async fn release_lease(
        &self,
        run_id: i64,
        id: &str,
        expected_rev: u64,
        release: &LeaseRelease,
        policy: LeasePolicy,
    ) -> Result<Result<LeaseChange, LeaseProblem>, StoreError> {
        let (id, release) = (id.to_owned(), release.clone());
        self.db
            .write(move |c| {
                let Some((kind, task_run, state, raw)) = read_lease_row(c, &id)? else {
                    return Ok(Err(LeaseProblem::NotFound(id)));
                };
                if task_run != run_id {
                    return Ok(Err(LeaseProblem::NotFound(id)));
                }
                if !lease_editable(state) {
                    return Ok(Err(LeaseProblem::State { task: id, state: state.as_str().to_owned() }));
                }
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                if data.lease_rev != expected_rev {
                    return Ok(Err(LeaseProblem::StaleRev { task: id, given: expected_rev, current: data.lease_rev }));
                }
                if release.files.is_empty() && release.exclusive.is_empty() && release.reads.is_empty() {
                    return Ok(Err(LeaseProblem::Empty));
                }
                for (field, old, drop) in [
                    ("files", &data.files, &release.files),
                    ("exclusive", &data.exclusive, &release.exclusive),
                    ("reads", &data.reads, &release.reads),
                ] {
                    for entry in drop {
                        if !old.contains(entry) {
                            return Ok(Err(LeaseProblem::NotPresent { field: field.to_owned(), entry: entry.clone() }));
                        }
                    }
                }
                if kind != "research" && !data.files.is_empty() {
                    let left = data.files.iter().filter(|f| !release.files.contains(f)).count();
                    if left == 0 {
                        return Ok(Err(LeaseProblem::WouldWiden));
                    }
                }
                data.files.retain(|f| !release.files.contains(f));
                data.exclusive.retain(|e| !release.exclusive.contains(e));
                data.reads.retain(|r| !release.reads.contains(r));
                write_lease(c, &id, &kind, &mut data, policy)
            })
            .await
    }
}

#[cfg(test)]
#[path = "lease_tests.rs"]
mod tests;
