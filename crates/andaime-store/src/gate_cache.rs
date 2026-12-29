//! Environment identity for the gate: what a check's result depends on besides the checked tree
//! and the command. It is stored with gate checks and in exec-id tags, so a persistent worker
//! journal never answers an old pass after the worker process restarted or its toolchain changed.
//!
//! The verified check cache lives here too: a key over the exact run, project, slot, tree, base,
//! command, timeout and environment, and the store API for entries that only cache passes.

use crate::query::query_one;
use crate::{Sql, Store, StoreError, TestCounts, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Bump this when [`CheckKey::key`]'s canonical field order or meaning changes.
pub const GATE_CACHE_SCHEMA: u16 = 1;

/// How long a new gate cache entry lives, in milliseconds (24 hours).
pub const GATE_CACHE_TTL_MS: i64 = 24 * 3_600_000;

/// What environment a check ran in.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvIdentity {
    pub project: String,
    pub worker_id: String,
    pub boot_id: String,
    pub os: String,
    pub arch: String,
    pub shell_env_digest: String,
    pub toolchain_digest: String,
}

impl EnvIdentity {
    /// The canonical string the digest covers. Bump the `env1` prefix when its meaning changes.
    fn canonical(&self) -> String {
        format!(
            "env1\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
            self.project,
            self.worker_id,
            self.boot_id,
            self.os,
            self.arch,
            self.shell_env_digest,
            self.toolchain_digest
        )
    }

    /// Full 64-hex digest over the canonical environment string (stored in `MainTest.env`).
    #[must_use]
    pub fn digest(&self) -> String {
        hex::encode(Sha256::digest(self.canonical().as_bytes()))
    }

    /// The short tag in gate check and done-test exec ids: first 12 hex chars of [`Self::digest`],
    /// or `""` when `boot_id` is empty (old worker: callers keep legacy exec ids).
    #[must_use]
    pub fn tag(&self) -> String {
        if self.boot_id.is_empty() {
            return String::new();
        }
        self.digest().get(..12).unwrap_or_default().to_owned()
    }

    /// Cache may read/write only when every component, including the toolchain probe, is present.
    #[must_use]
    pub fn complete(&self) -> bool {
        [
            &self.project,
            &self.worker_id,
            &self.boot_id,
            &self.os,
            &self.arch,
            &self.shell_env_digest,
            &self.toolchain_digest,
        ]
        .iter()
        .all(|part| !part.is_empty())
    }
}

/// The exact inputs of one cacheable check. The field order is part of the key contract: bump
/// [`GATE_CACHE_SCHEMA`] on any change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CheckKey {
    pub schema: u16,
    pub run_id: i64,
    pub project: String,
    /// The check's identity: `check:<name>`, `done-test` or `project-test` (never a bare name
    /// that a check could collide with).
    pub slot: String,
    pub tree_oid: String,
    pub base_oid: String,
    pub command: String,
    pub timeout_secs: u32,
    pub env: EnvIdentity,
}

impl CheckKey {
    /// SHA-256 hex of the canonical `\x1f`-joined fields, in struct order.
    #[must_use]
    pub fn key(&self) -> String {
        let canonical = [
            self.schema.to_string(),
            self.run_id.to_string(),
            self.project.clone(),
            self.slot.clone(),
            self.tree_oid.clone(),
            self.base_oid.clone(),
            self.command.clone(),
            self.timeout_secs.to_string(),
            self.env.project.clone(),
            self.env.worker_id.clone(),
            self.env.boot_id.clone(),
            self.env.os.clone(),
            self.env.arch.clone(),
            self.env.shell_env_digest.clone(),
            self.env.toolchain_digest.clone(),
        ]
        .join("\x1f");
        hex::encode(Sha256::digest(canonical.as_bytes()))
    }
}

/// One verified passing check in the gate cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckCacheEntry {
    pub key: String,
    pub project: String,
    pub run_id: i64,
    pub slot: String,
    pub tree_oid: String,
    pub base_oid: String,
    pub command: String,
    pub timeout_secs: u32,
    pub worker_id: String,
    pub boot_id: String,
    pub os: String,
    pub arch: String,
    pub shell_env_digest: String,
    pub toolchain_digest: String,
    pub tests: Option<TestCounts>,
    pub detail: String,
    pub created_at: i64,
    pub expires_at: i64,
}

impl Store {
    /// The live cache entry for `key`, or `None` when absent or expired. Expiry is enforced here,
    /// not only by the periodic pruner.
    ///
    /// # Errors
    /// The read failed or the stored row is corrupt.
    pub async fn gate_cache_get(&self, key: &str) -> Result<Option<CheckCacheEntry>, StoreError> {
        let key = key.to_owned();
        self.db
            .read(move |c| {
                let row = query_one(
                    c,
                    "SELECT key, project, run_id, slot, tree_oid, base_oid, command, timeout_secs, worker_id, boot_id,
                            os, arch, shell_env_digest, toolchain_digest, tests, detail, created_at, expires_at
                     FROM gate_cache WHERE key = ?1 AND kind = 'check' AND expires_at > ?2",
                    params![key, now_ms()],
                    |r| {
                        let tests: Option<String> = r.get(14)?;
                        Ok((
                            CheckCacheEntry {
                                key: r.get(0)?,
                                project: r.get(1)?,
                                run_id: r.get(2)?,
                                slot: r.get(3)?,
                                tree_oid: r.get(4)?,
                                base_oid: r.get(5)?,
                                command: r.get(6)?,
                                timeout_secs: r.get(7)?,
                                worker_id: r.get(8)?,
                                boot_id: r.get(9)?,
                                os: r.get(10)?,
                                arch: r.get(11)?,
                                shell_env_digest: r.get(12)?,
                                toolchain_digest: r.get(13)?,
                                tests: None,
                                detail: r.get(15)?,
                                created_at: r.get(16)?,
                                expires_at: r.get(17)?,
                            },
                            tests,
                        ))
                    },
                    "read a gate cache entry",
                )?;
                let Some((mut entry, tests)) = row else { return Ok(None) };
                entry.tests = match tests {
                    Some(text) => {
                        Some(serde_json::from_str(&text).map_err(|_| StoreError::Encode("gate cache tests"))?)
                    }
                    None => None,
                };
                Ok(Some(entry))
            })
            .await
    }

    /// Inserts or refreshes a passing cache entry. An existing row is updated only when the new
    /// entry expires later, so an older created entry never resurrects an expired row.
    ///
    /// # Errors
    /// The test counts cannot be encoded, or the write failed.
    pub async fn gate_cache_put(&self, entry: &CheckCacheEntry) -> Result<(), StoreError> {
        let entry = entry.clone();
        let tests = entry
            .tests
            .map(|tests| serde_json::to_string(&tests).map_err(|_| StoreError::Encode("gate cache tests")))
            .transpose()?;
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO gate_cache
                       (key, kind, project, run_id, slot, tree_oid, base_oid, command, timeout_secs, worker_id, boot_id,
                        os, arch, shell_env_digest, toolchain_digest, tests, detail, result, created_at, expires_at)
                     VALUES (?1, 'check', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, '',
                             ?17, ?18)
                     ON CONFLICT(key) DO UPDATE SET
                         project = excluded.project, run_id = excluded.run_id, slot = excluded.slot,
                         tree_oid = excluded.tree_oid, base_oid = excluded.base_oid, command = excluded.command,
                         timeout_secs = excluded.timeout_secs, worker_id = excluded.worker_id,
                         boot_id = excluded.boot_id, os = excluded.os, arch = excluded.arch,
                         shell_env_digest = excluded.shell_env_digest,
                         toolchain_digest = excluded.toolchain_digest, tests = excluded.tests,
                         detail = excluded.detail, created_at = excluded.created_at, expires_at = excluded.expires_at
                     WHERE excluded.expires_at > gate_cache.expires_at",
                    params![
                        entry.key,
                        entry.project,
                        entry.run_id,
                        entry.slot,
                        entry.tree_oid,
                        entry.base_oid,
                        entry.command,
                        entry.timeout_secs,
                        entry.worker_id,
                        entry.boot_id,
                        entry.os,
                        entry.arch,
                        entry.shell_env_digest,
                        entry.toolchain_digest,
                        tests,
                        entry.detail,
                        entry.created_at,
                        entry.expires_at,
                    ],
                )
                .ctx("store a gate cache entry")
                .map(drop)
            })
            .await
    }

    /// Deletes expired entries and caps each project to its newest `max_entries_per_project`
    /// entries. Returns how many rows were deleted.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_cache_prune(&self, now: i64, max_entries_per_project: usize) -> Result<usize, StoreError> {
        let max = i64::try_from(max_entries_per_project).unwrap_or(i64::MAX);
        self.db
            .write(move |c| {
                let expired = c
                    .execute("DELETE FROM gate_cache WHERE expires_at <= ?1", [now])
                    .ctx("prune expired gate cache entries")?;
                let capped = c
                    .execute(
                        "DELETE FROM gate_cache WHERE key IN (
                             SELECT g.key FROM gate_cache g
                             WHERE (SELECT COUNT(*) FROM gate_cache g2
                                    WHERE g2.project = g.project
                                      AND (g2.created_at > g.created_at
                                           OR (g2.created_at = g.created_at AND g2.key > g.key))) >= ?1
                         )",
                        [max],
                    )
                    .ctx("cap gate cache entries per project")?;
                Ok(expired + capped)
            })
            .await
    }

    /// The cached baseline verdict (`passed`, `detail`) of a configured check on the base main
    /// tree, bound to the exact project, slot, tree, command, timeout and environment. Live
    /// entries only; `None` when absent or expired.
    ///
    /// # Errors
    /// The read failed or the stored row is corrupt.
    pub async fn gate_baseline_get(&self, key: &str) -> Result<Option<(bool, String)>, StoreError> {
        let key = key.to_owned();
        self.db
            .read(move |c| {
                let row: Option<(String, String)> = query_one(
                    c,
                    "SELECT result, detail FROM gate_cache
                     WHERE key = ?1 AND kind = 'baseline' AND expires_at > ?2",
                    params![key, now_ms()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read a baseline cache entry",
                )?;
                Ok(row.map(|(result, detail)| (result == "pass", detail)))
            })
            .await
    }

    /// Whether `command` passed on exactly the tree `tree_oid` in this run, on any worker: in the
    /// gate, or on main by itself.
    ///
    /// # Errors
    /// The read failed.
    pub async fn passed_somewhere(&self, run_id: i64, tree_oid: &str, command: &str) -> Result<bool, StoreError> {
        let (tree_oid, command) = (tree_oid.to_owned(), command.to_owned());
        self.db
            .read(move |c| {
                let row = query_one(
                    c,
                    "SELECT 1 FROM gate_cache
                     WHERE run_id = ?1 AND tree_oid = ?2 AND command = ?3 AND expires_at > ?4
                       AND (kind = 'check' OR (kind = 'baseline' AND result = 'pass'))
                     LIMIT 1",
                    params![run_id, tree_oid, command, now_ms()],
                    |r| r.get::<_, i64>(0),
                    "find where a check passed",
                )?;
                Ok(row.is_some())
            })
            .await
    }

    /// Whether a check that ran as `tag` says ([`crate::GateCheck::ran`]) passed on exactly the tree
    /// `tree_oid` in an attempt or a batch of this run begun at `since` (ms) or later.
    ///
    /// # Errors
    /// The read failed.
    pub async fn passed_in_the_gate(
        &self,
        run_id: i64,
        tree_oid: &str,
        tag: &str,
        since: i64,
    ) -> Result<bool, StoreError> {
        let (tree_oid, tag) = (tree_oid.to_owned(), tag.to_owned());
        self.db
            .read(move |c| {
                let row = query_one(
                    c,
                    "SELECT 1 FROM (
                         SELECT checks FROM gate_attempt WHERE run_id = ?1 AND tree_sha = ?2 AND created_at >= ?4
                         UNION ALL
                         SELECT checks FROM gate_batch WHERE run_id = ?1 AND tree_sha = ?2 AND created_at >= ?4
                     ) AS tried, json_each(tried.checks) AS ran
                     WHERE json_extract(ran.value, '$.ran') = ?3 AND json_extract(ran.value, '$.state') = 'pass'
                     LIMIT 1",
                    params![run_id, tree_oid, tag, since],
                    |r| r.get::<_, i64>(0),
                    "find where the gate saw a check pass",
                )?;
                Ok(row.is_some())
            })
            .await
    }

    /// Inserts or refreshes a baseline verdict (pass or fail). Baseline rows live in the same
    /// table as passing check entries but under `kind = 'baseline'`, so `gate_cache_get` never
    /// returns them as a check pass.
    ///
    /// # Errors
    /// The write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_baseline_put(
        &self,
        key: &str,
        project: &str,
        run_id: i64,
        slot: &str,
        tree_oid: &str,
        command: &str,
        timeout_secs: u32,
        env: &EnvIdentity,
        passed: bool,
        detail: &str,
        created_at: i64,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let key = key.to_owned();
        let project = project.to_owned();
        let slot = slot.to_owned();
        let tree_oid = tree_oid.to_owned();
        let command = command.to_owned();
        let detail = detail.to_owned();
        let result = if passed { "pass" } else { "fail" };
        let env = env.clone();
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO gate_cache
                       (key, kind, project, run_id, slot, tree_oid, base_oid, command, timeout_secs, worker_id, boot_id,
                        os, arch, shell_env_digest, toolchain_digest, tests, detail, result, created_at, expires_at)
                     VALUES (?1, 'baseline', ?2, ?3, ?4, ?5, '', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, ?14, ?15,
                             ?16, ?17)
                     ON CONFLICT(key) DO UPDATE SET
                         project = excluded.project, run_id = excluded.run_id, slot = excluded.slot,
                         tree_oid = excluded.tree_oid, command = excluded.command,
                         timeout_secs = excluded.timeout_secs, worker_id = excluded.worker_id,
                         boot_id = excluded.boot_id, os = excluded.os, arch = excluded.arch,
                         shell_env_digest = excluded.shell_env_digest,
                         toolchain_digest = excluded.toolchain_digest, detail = excluded.detail,
                         result = excluded.result, created_at = excluded.created_at,
                         expires_at = excluded.expires_at
                     WHERE excluded.expires_at > gate_cache.expires_at",
                    params![
                        key,
                        project,
                        run_id,
                        slot,
                        tree_oid,
                        command,
                        timeout_secs,
                        env.worker_id,
                        env.boot_id,
                        env.os,
                        env.arch,
                        env.shell_env_digest,
                        env.toolchain_digest,
                        detail,
                        result,
                        created_at,
                        expires_at,
                    ],
                )
                .ctx("store a baseline cache entry")
                .map(drop)
            })
            .await
    }
}

#[cfg(test)]
#[path = "gate_cache_tests.rs"]
mod tests;
