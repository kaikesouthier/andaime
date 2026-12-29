//! All members of a batch land in one transaction.

mod member;

use super::{BatchBinding, ENTRY_COLS, GateBatchEntryRow, encode, entry_from_row, refused_none};
use crate::query::{one_row, query_all, query_one};
use crate::{MainTest, Sql, Store, StoreError, TestCounts, now_ms};
use rusqlite::{Connection, params};

impl Store {
    /// Lands every member of a batch in one strict transaction: each member attempt, gate entry
    /// and task move to `merged` (the gate row keeps the member's individual checks and records
    /// `checks_commit_sha`/`checks_tree_sha` as the member's checked candidate, while
    /// `commit_sha` is the batch head), one test sample and one main verdict are written, and
    /// `refresh_ready` returns the newly ready task ids. A retry of an already merged batch at
    /// the same commit is idempotent and adds nothing; any state mismatch rolls everything back
    /// and returns `Ok(None)`.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn gate_batch_merged(
        &self,
        batch_id: i64,
        commit: &str,
        sample: Option<TestCounts>,
        main_test: Option<&MainTest>,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let commit = commit.to_owned();
        let main_test = main_test.cloned();
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let batch = Batch::read(c, batch_id)?;
                if batch.has_landed(&commit)? {
                    return Ok(Vec::new());
                }
                let landing = Landing { c, batch_id, run_id: batch.run_id, commit: &commit, now };
                for entry in &landing.members()? {
                    if entry.base_sha != batch.base_sha {
                        return Err(StoreError::Refused("a batch member has another base"));
                    }
                    landing.land_member(entry)?;
                }
                landing.finish(batch, sample, main_test)?;
                crate::tasks::refresh_ready(c, landing.run_id)
            })
            .await;
        refused_none(result)
    }
}

/// The row of a batch that is to be merged.
struct Batch {
    run_id: i64,
    state: String,
    base_sha: String,
    head_sha: Option<String>,
    tree_sha: Option<String>,
    sample: Option<String>,
    main_test: Option<String>,
}

impl Batch {
    fn read(c: &Connection, id: i64) -> Result<Self, StoreError> {
        query_one(
            c,
            "SELECT run_id, state, base_sha, head_sha, tree_sha, sample, main_test
             FROM gate_batch WHERE id = ?1",
            [id],
            |r| {
                Ok(Self {
                    run_id: r.get(0)?,
                    state: r.get(1)?,
                    base_sha: r.get(2)?,
                    head_sha: r.get(3)?,
                    tree_sha: r.get(4)?,
                    sample: r.get(5)?,
                    main_test: r.get(6)?,
                })
            },
            "read the batch being merged",
        )?
        .ok_or(StoreError::Refused("the gate batch does not exist"))
    }

    /// Whether it is merged at `commit` already. Refused when it is not ready to be merged there.
    fn has_landed(&self, commit: &str) -> Result<bool, StoreError> {
        let is_head = self.head_sha.as_deref() == Some(commit);
        match self.state.as_str() {
            "merged" if is_head => Ok(true),
            "merged" => Err(StoreError::Refused("the batch was already merged elsewhere")),
            "ready" | "landing" if is_head => Ok(false),
            "ready" | "landing" => Err(StoreError::Refused("the commit is not the batch head")),
            _ => Err(StoreError::Refused("the batch is not ready to merge")),
        }
    }
}

/// A batch that lands, within the one transaction of it all.
struct Landing<'a> {
    c: &'a Connection,
    batch_id: i64,
    run_id: i64,
    /// The head of the batch, which main gets.
    commit: &'a str,
    now: i64,
}

impl Landing<'_> {
    /// The members, in their order.
    fn members(&self) -> Result<Vec<GateBatchEntryRow>, StoreError> {
        let entries = query_all(
            self.c,
            &format!("SELECT {ENTRY_COLS} FROM gate_batch_entry WHERE batch_id = ?1 ORDER BY rank, gate_id"),
            [self.batch_id],
            entry_from_row,
            ("prepare batch entries to merge", "list batch entries to merge"),
        )?;
        if entries.is_empty() {
            return Err(StoreError::Refused("the batch has no entries"));
        }
        Ok(entries)
    }

    /// Merges the batch's own row, and adds what its tests said: the caller's word, else what the row
    /// has recorded.
    fn finish(&self, batch: Batch, sample: Option<TestCounts>, main_test: Option<MainTest>) -> Result<(), StoreError> {
        let recorded: Option<TestCounts> = batch.sample.as_deref().and_then(|text| serde_json::from_str(text).ok());
        let sample = sample.or(recorded);
        let verdict = self.verdict(main_test, batch.main_test.as_deref());
        self.merge_batch(batch.tree_sha, sample.as_ref(), verdict.as_ref())?;
        if let Some(counts) = sample {
            self.add_sample(counts)?;
        }
        if let Some(test) = &verdict {
            crate::runs::put_main_test(self.c, self.run_id, test)?;
        }
        Ok(())
    }

    /// The main verdict is written only when bound to the exact head commit.
    fn verdict(&self, given: Option<MainTest>, recorded: Option<&str>) -> Option<MainTest> {
        let of_the_head = |test: &MainTest| test.commit == self.commit;
        given
            .filter(of_the_head)
            .or_else(|| recorded.and_then(|text| serde_json::from_str(text).ok()).filter(of_the_head))
    }

    fn merge_batch(
        &self,
        tree_sha: Option<String>,
        sample: Option<&TestCounts>,
        verdict: Option<&MainTest>,
    ) -> Result<(), StoreError> {
        let sample = sample.map(|s| encode(s, "test counts")).transpose()?;
        let main_test = verdict.map(|m| encode(m, "main's done-test")).transpose()?;
        let binding = self.binding(tree_sha, verdict)?;
        let changed = self
            .c
            .execute(
                "UPDATE gate_batch SET state = 'merged', sample = ?2, main_test = ?3, binding = ?5,
                     ended_at = ?4
                 WHERE id = ?1 AND state IN ('ready', 'landing')",
                params![self.batch_id, sample, main_test, self.now, binding],
            )
            .ctx("merge a gate batch")?;
        one_row(changed, "the gate batch moved")
    }

    /// The batch's binding record, with the combined tree that its own checks covered.
    fn binding(&self, tree_sha: Option<String>, verdict: Option<&MainTest>) -> Result<String, StoreError> {
        let text: String = query_one(
            self.c,
            "SELECT binding FROM gate_batch WHERE id = ?1",
            [self.batch_id],
            |r| r.get(0),
            "read the batch binding",
        )?
        .ok_or(StoreError::Refused("the batch disappeared"))?;
        let mut binding: BatchBinding = serde_json::from_str(&text).map_err(|_| StoreError::Encode("batch binding"))?;
        binding.checks_commit_sha = Some(self.commit.to_owned());
        binding.checks_tree_sha = tree_sha;
        binding.main_test_commit = verdict.map(|m| m.commit.clone());
        encode(&binding, "batch binding")
    }

    fn add_sample(&self, counts: TestCounts) -> Result<(), StoreError> {
        self.c
            .execute(
                "INSERT INTO test_samples (run_id, at, passing, defined) VALUES (?1, ?2, ?3, ?4)",
                params![self.run_id, self.now, counts.passed, counts.passed.saturating_add(counts.failed)],
            )
            .ctx("add a batch test sample")
            .map(drop)
    }
}

#[cfg(test)]
#[path = "land_tests.rs"]
mod tests;
