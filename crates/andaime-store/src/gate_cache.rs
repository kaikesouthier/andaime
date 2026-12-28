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
mod tests {
    use super::*;
    use crate::testing::store;

    fn env() -> EnvIdentity {
        EnvIdentity {
            project: "demo".into(),
            worker_id: "w-01".into(),
            boot_id: "boot-a".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            shell_env_digest: "0123456789abcdef".into(),
            toolchain_digest: "fedcba9876543210".into(),
        }
    }

    fn key() -> CheckKey {
        CheckKey {
            schema: GATE_CACHE_SCHEMA,
            run_id: 1,
            project: "demo".into(),
            slot: "check:unit".into(),
            tree_oid: "t".repeat(40),
            base_oid: "b".repeat(40),
            command: "cargo test".into(),
            timeout_secs: 600,
            env: env(),
        }
    }

    fn entry(project: &str, key: &str, created_at: i64, expires_at: i64) -> CheckCacheEntry {
        CheckCacheEntry {
            key: key.to_owned(),
            project: project.to_owned(),
            run_id: 1,
            slot: "check:unit".into(),
            tree_oid: "t".repeat(40),
            base_oid: "b".repeat(40),
            command: "cargo test".into(),
            timeout_secs: 600,
            worker_id: "w-01".into(),
            boot_id: "boot-a".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            shell_env_digest: "0123456789abcdef".into(),
            toolchain_digest: "fedcba9876543210".into(),
            tests: Some(TestCounts { passed: 5, failed: 0 }),
            detail: "5 passed, 0 failed".into(),
            created_at,
            expires_at,
        }
    }

    #[test]
    fn env_tag_is_empty_without_boot_id() {
        let mut e = env();
        assert_eq!(e.tag().len(), 12);
        assert_eq!(e.digest().len(), 64);
        e.boot_id.clear();
        assert_eq!(e.tag(), "", "no boot id -> legacy exec ids");
        assert!(!e.digest().is_empty(), "the digest still exists");
        assert!(!e.complete(), "no boot id -> cache is off");
    }

    #[test]
    fn env_digest_changes_with_boot_os_arch_shell_env_or_toolchain() {
        let base = env();
        let tag = base.tag();
        for mutate in [
            (|e: &mut EnvIdentity| e.project.push('x')) as fn(&mut EnvIdentity),
            |e: &mut EnvIdentity| e.worker_id.push('x'),
            |e: &mut EnvIdentity| e.boot_id.push('x'),
            |e: &mut EnvIdentity| e.os.push('x'),
            |e: &mut EnvIdentity| e.arch.push('x'),
            |e: &mut EnvIdentity| e.shell_env_digest.push('x'),
            |e: &mut EnvIdentity| e.toolchain_digest.push('x'),
        ] {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert_ne!(changed.digest(), base.digest());
            assert_ne!(changed.tag(), tag);
        }
    }

    #[test]
    fn env_is_complete_only_with_a_probe_and_boot_id() {
        let e = env();
        assert!(e.complete());
        let mut partial = e.clone();
        partial.toolchain_digest.clear();
        assert!(!partial.complete(), "a missing probe disables the cache");
        let mut empty = e.clone();
        empty.shell_env_digest.clear();
        assert!(!empty.complete());
    }

    #[test]
    fn cache_key_changes_with_every_component() {
        let base = key();
        let k = base.key();
        assert_eq!(k.len(), 64);
        assert_eq!(k, base.key(), "stable");
        for mutate in [
            (|c: &mut CheckKey| c.schema += 1) as fn(&mut CheckKey),
            |c: &mut CheckKey| c.run_id += 1,
            |c: &mut CheckKey| c.project.push('x'),
            |c: &mut CheckKey| c.slot.push('x'),
            |c: &mut CheckKey| c.tree_oid.push('x'),
            |c: &mut CheckKey| c.base_oid.push('x'),
            |c: &mut CheckKey| c.command.push('x'),
            |c: &mut CheckKey| c.timeout_secs += 1,
            |c: &mut CheckKey| c.env.project.push('x'),
            |c: &mut CheckKey| c.env.worker_id.push('x'),
            |c: &mut CheckKey| c.env.boot_id.push('x'),
            |c: &mut CheckKey| c.env.os.push('x'),
            |c: &mut CheckKey| c.env.arch.push('x'),
            |c: &mut CheckKey| c.env.shell_env_digest.push('x'),
            |c: &mut CheckKey| c.env.toolchain_digest.push('x'),
        ] {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert_ne!(changed.key(), k, "a changed component must change the key");
        }
    }

    #[tokio::test]
    async fn cache_entries_round_trip_with_tests_and_expiry() {
        let (_d, s) = store().await;
        let future = now_ms() + 60_000;
        let mut e = entry("demo", "k1", now_ms(), future);
        s.gate_cache_put(&e).await.unwrap();
        assert_eq!(s.gate_cache_get("k1").await.unwrap(), Some(e.clone()));

        let mut no_tests = entry("demo", "k2", now_ms(), future);
        no_tests.tests = None;
        no_tests.detail = "passed".into();
        s.gate_cache_put(&no_tests).await.unwrap();
        let got = s.gate_cache_get("k2").await.unwrap().unwrap();
        assert_eq!((got.tests, got.detail.as_str()), (None, "passed"));

        // A newer entry refreshes the row; an older one does not overwrite it.
        let mut newer = e.clone();
        newer.detail = "newer".into();
        newer.created_at += 10;
        newer.expires_at += 10;
        s.gate_cache_put(&newer).await.unwrap();
        assert_eq!(s.gate_cache_get("k1").await.unwrap().unwrap().detail, "newer");
        e.detail = "older".into();
        s.gate_cache_put(&e).await.unwrap();
        assert_eq!(s.gate_cache_get("k1").await.unwrap().unwrap().detail, "newer");

        // An expired row is never returned, even before the pruner runs.
        let mut expired = entry("demo", "k3", now_ms() - 10_000, now_ms() - 1);
        expired.tests = None;
        s.gate_cache_put(&expired).await.unwrap();
        assert_eq!(s.gate_cache_get("k3").await.unwrap(), None);
        assert!(s.gate_cache_get("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn baseline_entries_round_trip_but_never_read_as_check_passes() {
        let (_d, s) = store().await;
        let future = now_ms() + 60_000;
        let e = entry("demo", "bk1", now_ms(), future);
        s.gate_baseline_put(
            "bk1",
            &e.project,
            e.run_id,
            "baseline:check:build",
            &e.tree_oid,
            &e.command,
            e.timeout_secs,
            &env(),
            false,
            "error: red main",
            e.created_at,
            future,
        )
        .await
        .unwrap();
        assert_eq!(s.gate_baseline_get("bk1").await.unwrap(), Some((false, "error: red main".into())));
        let passed = async |run, tree: &str, command: &str| s.passed_somewhere(run, tree, command).await.unwrap();
        assert!(!passed(e.run_id, &e.tree_oid, &e.command).await, "a failure is no pass");
        assert_eq!(s.gate_cache_get("bk1").await.unwrap(), None, "a baseline row is never served as a check pass");
        s.gate_baseline_put(
            "bk1",
            &e.project,
            e.run_id,
            "baseline:check:build",
            &e.tree_oid,
            &e.command,
            e.timeout_secs,
            &env(),
            true,
            "",
            e.created_at + 5,
            future + 5,
        )
        .await
        .unwrap();
        assert_eq!(s.gate_baseline_get("bk1").await.unwrap(), Some((true, String::new())));
        assert!(passed(e.run_id, &e.tree_oid, &e.command).await);
        for (run, tree, command) in [
            (e.run_id + 1, e.tree_oid.as_str(), e.command.as_str()),
            (e.run_id, "another", e.command.as_str()),
            (e.run_id, e.tree_oid.as_str(), "another"),
        ] {
            assert!(!passed(run, tree, command).await, "{run} {tree} {command}");
        }
        assert_eq!(s.gate_baseline_get("missing").await.unwrap(), None);

        // Expired baseline verdicts are not returned.
        let past = now_ms() - 10_000;
        s.gate_baseline_put(
            "bk2",
            "demo",
            1,
            "baseline:check:build",
            "t",
            "cmd",
            60,
            &env(),
            false,
            "old",
            past,
            past + 1,
        )
        .await
        .unwrap();
        assert_eq!(s.gate_baseline_get("bk2").await.unwrap(), None);
    }

    #[tokio::test]
    async fn cache_prune_drops_expired_and_caps_a_project_to_the_newest_entries() {
        let (_d, s) = store().await;
        let future = now_ms() + 60_000;
        for (key, created) in [("a1", 1), ("a2", 2), ("a3", 3), ("a4", 4)] {
            let mut e = entry("alpha", key, created, future);
            e.tests = None;
            s.gate_cache_put(&e).await.unwrap();
        }
        let mut b = entry("beta", "b1", 1, future);
        b.tests = None;
        s.gate_cache_put(&b).await.unwrap();
        assert_eq!(s.gate_cache_prune(50, 2).await.unwrap(), 2, "two oldest alpha entries are capped");
        assert!(s.gate_cache_get("a1").await.unwrap().is_none());
        assert!(s.gate_cache_get("a2").await.unwrap().is_none());
        assert!(s.gate_cache_get("a3").await.unwrap().is_some());
        assert!(s.gate_cache_get("a4").await.unwrap().is_some());
        assert!(s.gate_cache_get("b1").await.unwrap().is_some(), "another project is not touched");
        assert_eq!(s.gate_cache_prune(future + 1, 2).await.unwrap(), 3, "all expired rows are dropped");
        assert!(s.gate_cache_get("a3").await.unwrap().is_none());
        assert!(s.gate_cache_get("b1").await.unwrap().is_none());
    }
}
