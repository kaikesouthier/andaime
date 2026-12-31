//! Tokens per UTC day, provider and model (`usage_daily`): what budgets count and the Providers
//! page shows. A controller restart reads the day back, so the day's spend is kept. The same
//! counts per role (`usage_by_role`), per project (`usage_by_project`) and per provider key and
//! billing account (`usage_by_key`) as well: who spent them, for `andaime status` and the
//! Providers page. Each request is added to all of them in one write, so a day's rows per role and
//! per key add up to its rows per provider and model (legacy requests carry an empty key), and
//! those per project do but for the requests that no project made.
//!
//! One absurd report (a gateway's `u64::MAX`) must not break the day: each request's counts are
//! capped at [`MAX_REQUEST_TOKENS`], the sums saturate at `i64::MAX` inside SQL (an overflowing
//! `+` would turn the column into a REAL), and a count that is not a non-negative integer reads
//! back saturated rather than failing the whole day. Every table follows these rules.

use crate::query::query_all;
use crate::{Sql, Store, StoreError};
use andaime_core::Usage;
use rusqlite::params;
use rusqlite::types::ValueRef;
use serde::{Deserialize, Serialize};

/// The most tokens one request is counted for, per kind: far past any model's context window
/// and answer, and small enough that `i64::MAX` holds millions of such requests.
pub const MAX_REQUEST_TOKENS: u64 = 1 << 40;

/// One day's tokens of one model.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRow {
    /// `YYYY-MM-DD`, UTC.
    pub day: String,
    pub provider: String,
    pub model: String,
    pub requests: u64,
    /// Prompt tokens, cached ones included.
    pub input: u64,
    /// Completion tokens, reasoning included.
    pub output: u64,
    /// Prompt tokens served from the provider's cache.
    pub cached: u64,
}

/// One day's tokens of one model, spent by one role.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleUsageRow {
    /// `YYYY-MM-DD`, UTC.
    pub day: String,
    pub provider: String,
    pub model: String,
    /// Who sent the requests: `andaime_core::UsageRole`'s name, as booked.
    pub role: String,
    pub requests: u64,
    /// Prompt tokens, cached ones included.
    pub input: u64,
    /// Completion tokens, reasoning included.
    pub output: u64,
    /// Prompt tokens served from the provider's cache.
    pub cached: u64,
}

/// One day's tokens of one model, spent by one project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectUsageRow {
    /// `YYYY-MM-DD`, UTC.
    pub day: String,
    pub provider: String,
    pub model: String,
    pub project: String,
    pub requests: u64,
    /// Prompt tokens, cached ones included.
    pub input: u64,
    /// Completion tokens, reasoning included.
    pub output: u64,
    /// Prompt tokens served from the provider's cache.
    pub cached: u64,
}

/// One day's tokens of one model, spent by one key of a provider under its billing account. A
/// legacy provider without explicit keys has an empty `key` and `account`; the budget reads those
/// through the provider's own account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyUsageRow {
    /// `YYYY-MM-DD`, UTC.
    pub day: String,
    pub provider: String,
    pub key: String,
    pub account: String,
    pub model: String,
    /// Who sent the requests: `andaime_core::UsageRole`'s name, as booked.
    pub role: String,
    /// The project whose share made the request; empty when none.
    pub project: String,
    pub requests: u64,
    /// Prompt tokens, cached ones included.
    pub input: u64,
    /// Completion tokens, reasoning included.
    pub output: u64,
    /// Prompt tokens served from the provider's cache.
    pub cached: u64,
}

/// What an upsert of one request adds to a row already there: a request, and each count, every
/// sum stopping at `i64::MAX`. A macro so the tables' statements share it as one literal.
macro_rules! add_one_request {
    () => {
        "requests = MIN(requests, 9223372036854775806) + 1,
         input = CASE WHEN input > 9223372036854775807 - excluded.input
                      THEN 9223372036854775807 ELSE input + excluded.input END,
         output = CASE WHEN output > 9223372036854775807 - excluded.output
                       THEN 9223372036854775807 ELSE output + excluded.output END,
         cached = CASE WHEN cached > 9223372036854775807 - excluded.cached
                       THEN 9223372036854775807 ELSE cached + excluded.cached END"
    };
}

const ADD_DAILY: &str = concat!(
    "INSERT INTO usage_daily (day, provider, model, requests, input, output, cached)
     VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)
     ON CONFLICT (day, provider, model) DO UPDATE SET ",
    add_one_request!()
);

const ADD_BY_ROLE: &str = concat!(
    "INSERT INTO usage_by_role (day, provider, model, role, requests, input, output, cached)
     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7)
     ON CONFLICT (day, provider, model, role) DO UPDATE SET ",
    add_one_request!()
);

const ADD_BY_PROJECT: &str = concat!(
    "INSERT INTO usage_by_project (day, provider, model, project, requests, input, output, cached)
     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7)
     ON CONFLICT (day, provider, model, project) DO UPDATE SET ",
    add_one_request!()
);

const ADD_BY_KEY: &str = concat!(
    "INSERT INTO usage_by_key (day, provider, key, account, model, role, project, requests, input, output, cached)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10)
     ON CONFLICT (day, provider, key, account, model, role, project) DO UPDATE SET ",
    add_one_request!()
);

/// One request's count, capped at [`MAX_REQUEST_TOKENS`].
fn int(n: u64) -> i64 {
    i64::try_from(n.min(MAX_REQUEST_TOKENS)).unwrap_or(i64::MAX)
}

/// A stored count: an integer below 0 reads as 0; a REAL (an overflowed sum from before the
/// sums saturated) reads saturated at `i64::MAX`; anything else as 0.
fn count(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<u64> {
    Ok(match r.get_ref(idx)? {
        ValueRef::Integer(n) => u64::try_from(n).unwrap_or(0),
        ValueRef::Real(f) => saturate(f),
        ValueRef::Null | ValueRef::Text(_) | ValueRef::Blob(_) => 0,
    })
}

/// A float count in `0..=i64::MAX`: `as` saturates a float into an integer, NaN to 0.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn saturate(f: f64) -> u64 {
    (f as u64).min(i64::MAX.unsigned_abs())
}

impl Store {
    /// Adds one request of `role` to its day, provider and model, to its role's row of them, to
    /// that of the `project` that made it, if one did, and to the row of the selected `key` of
    /// its billing `account` (both empty for a legacy provider without explicit keys), in one
    /// write. Each count is capped at [`MAX_REQUEST_TOKENS`]; the day's sums stop at `i64::MAX`.
    ///
    /// # Errors
    /// The write failed.
    #[allow(clippy::too_many_arguments)] // one row's columns, in table order
    pub async fn add_usage(
        &self,
        day: &str,
        provider: &str,
        model: &str,
        role: &str,
        project: Option<&str>,
        key: Option<&str>,
        account: Option<&str>,
        usage: &Usage,
    ) -> Result<(), StoreError> {
        let (day, provider, model, role) = (day.to_owned(), provider.to_owned(), model.to_owned(), role.to_owned());
        let (key, account) = (key.unwrap_or_default().to_owned(), account.unwrap_or_default().to_owned());
        let project = project.map(str::to_owned);
        let (input, output, cached) = (int(usage.input_tokens), int(usage.output_tokens), int(usage.cache_read_tokens));
        self.db
            .write(move |c| {
                c.execute(ADD_DAILY, params![day, provider, model, input, output, cached]).ctx("add usage")?;
                c.execute(ADD_BY_ROLE, params![day, provider, model, role, input, output, cached])
                    .ctx("add usage by role")?;
                let by_key_project = project.as_deref().unwrap_or_default().to_owned();
                if let Some(project) = project {
                    c.execute(ADD_BY_PROJECT, params![day, provider, model, project, input, output, cached])
                        .ctx("add usage by project")?;
                }
                c.execute(
                    ADD_BY_KEY,
                    params![day, provider, key, account, model, role, by_key_project, input, output, cached],
                )
                .ctx("add usage by key")?;
                Ok(())
            })
            .await
    }

    /// Every provider's and model's tokens on `day`, by provider then model.
    ///
    /// # Errors
    /// The read failed.
    pub async fn usage_on(&self, day: &str) -> Result<Vec<UsageRow>, StoreError> {
        let day = day.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT day, provider, model, requests, input, output, cached FROM usage_daily
                     WHERE day = ?1 ORDER BY provider, model",
                    [day],
                    |r| {
                        Ok(UsageRow {
                            day: r.get(0)?,
                            provider: r.get(1)?,
                            model: r.get(2)?,
                            requests: count(r, 3)?,
                            input: count(r, 4)?,
                            output: count(r, 5)?,
                            cached: count(r, 6)?,
                        })
                    },
                    ("prepare the day's usage", "read a usage row"),
                )
            })
            .await
    }

    /// The tokens that were read and written on every day together, and those of `day`.
    ///
    /// # Errors
    /// The read failed.
    pub async fn tokens_used(&self, day: &str) -> Result<(u64, u64), StoreError> {
        let day = day.to_owned();
        self.db
            .read(move |c| {
                c.query_row(
                    "SELECT TOTAL(input) + TOTAL(output), TOTAL(CASE WHEN day = ?1 THEN input + output END)
                     FROM usage_daily",
                    [day],
                    |r| Ok((count(r, 0)?, count(r, 1)?)),
                )
                .ctx("add up the usage of every day")
            })
            .await
    }

    /// Every role's tokens on `day`, per provider and model, by provider, model then role.
    ///
    /// # Errors
    /// The read failed.
    pub async fn usage_by_role_on(&self, day: &str) -> Result<Vec<RoleUsageRow>, StoreError> {
        let day = day.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT day, provider, model, role, requests, input, output, cached FROM usage_by_role
                     WHERE day = ?1 ORDER BY provider, model, role",
                    [day],
                    |r| {
                        Ok(RoleUsageRow {
                            day: r.get(0)?,
                            provider: r.get(1)?,
                            model: r.get(2)?,
                            role: r.get(3)?,
                            requests: count(r, 4)?,
                            input: count(r, 5)?,
                            output: count(r, 6)?,
                            cached: count(r, 7)?,
                        })
                    },
                    ("prepare the day's usage by role", "read a usage row by role"),
                )
            })
            .await
    }

    /// Every project's tokens on `day`, per provider and model, by project, provider then model.
    ///
    /// # Errors
    /// The read failed.
    pub async fn usage_by_project_on(&self, day: &str) -> Result<Vec<ProjectUsageRow>, StoreError> {
        let day = day.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT day, provider, model, project, requests, input, output, cached FROM usage_by_project
                     WHERE day = ?1 ORDER BY project, provider, model",
                    [day],
                    |r| {
                        Ok(ProjectUsageRow {
                            day: r.get(0)?,
                            provider: r.get(1)?,
                            model: r.get(2)?,
                            project: r.get(3)?,
                            requests: count(r, 4)?,
                            input: count(r, 5)?,
                            output: count(r, 6)?,
                            cached: count(r, 7)?,
                        })
                    },
                    ("prepare the day's usage by project", "read a usage row by project"),
                )
            })
            .await
    }

    /// Every key's tokens on `day`, per provider, key, billing account, model, role and project,
    /// ordered by provider, key, account, model, role then project.
    ///
    /// # Errors
    /// The read failed.
    pub async fn usage_by_key_on(&self, day: &str) -> Result<Vec<KeyUsageRow>, StoreError> {
        let day = day.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT day, provider, key, account, model, role, project, requests, input, output, cached
                     FROM usage_by_key WHERE day = ?1 ORDER BY provider, key, account, model, role, project",
                    [day],
                    |r| {
                        Ok(KeyUsageRow {
                            day: r.get(0)?,
                            provider: r.get(1)?,
                            key: r.get(2)?,
                            account: r.get(3)?,
                            model: r.get(4)?,
                            role: r.get(5)?,
                            project: r.get(6)?,
                            requests: count(r, 7)?,
                            input: count(r, 8)?,
                            output: count(r, 9)?,
                            cached: count(r, 10)?,
                        })
                    },
                    ("prepare the day's usage by key", "read a usage row by key"),
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyUsageRow, MAX_REQUEST_TOKENS, ProjectUsageRow, RoleUsageRow};
    use crate::Sql;
    use crate::testing::store;
    use andaime_core::Usage;

    #[tokio::test]
    async fn usage_adds_up_per_day_provider_and_model() {
        let (_d, s) = store().await;
        let u = Usage { input_tokens: 100, output_tokens: 20, reasoning_tokens: 5, cache_read_tokens: 60 };
        s.add_usage("2026-12-18", "deepseek", "flash", "worker", None, None, None, &u).await.unwrap();
        s.add_usage("2026-12-18", "deepseek", "flash", "worker", None, None, None, &u).await.unwrap();
        s.add_usage("2026-12-18", "deepseek", "pro", "plan", None, None, None, &u).await.unwrap();
        s.add_usage("2026-12-19", "deepseek", "flash", "worker", None, None, None, &u).await.unwrap();
        let day = s.usage_on("2026-12-18").await.unwrap();
        assert_eq!(day.len(), 2);
        let flash = &day[0];
        assert_eq!(
            (flash.model.as_str(), flash.requests, flash.input, flash.output, flash.cached),
            ("flash", 2, 200, 40, 120)
        );
        assert_eq!(day[1].model, "pro");
        assert_eq!(s.usage_on("2026-12-19").await.unwrap().len(), 1);
        assert!(s.usage_on("2026-12-20").await.unwrap().is_empty());
        assert_eq!(s.tokens_used("2026-12-18").await.unwrap(), (4 * 120, 3 * 120));
        assert_eq!(s.tokens_used("2026-12-20").await.unwrap(), (4 * 120, 0));
    }

    #[tokio::test]
    async fn huge_counts_are_capped_and_sums_saturate() {
        let (_d, s) = store().await;
        let u = Usage { input_tokens: u64::MAX, output_tokens: 7, ..Usage::default() };
        s.add_usage("2026-12-18", "p", "m", "worker", None, None, None, &u).await.unwrap();
        let row = &s.usage_on("2026-12-18").await.unwrap()[0];
        assert_eq!((row.input, row.output), (MAX_REQUEST_TOKENS, 7), "one request counts at most the cap");
        // Sums stop at i64::MAX instead of turning the column into a REAL.
        let max = u64::try_from(i64::MAX).unwrap();
        s.db.write(move |c| c.execute("UPDATE usage_daily SET input = ?1", [i64::MAX]).ctx("set").map(drop))
            .await
            .unwrap();
        s.add_usage("2026-12-18", "p", "m", "worker", None, None, None, &u).await.unwrap();
        let row = &s.usage_on("2026-12-18").await.unwrap()[0];
        assert_eq!((row.requests, row.input, row.output), (2, max, 14));
    }

    #[tokio::test]
    async fn counts_that_are_not_integers_read_back_saturated() {
        let (_d, s) = store().await;
        s.add_usage("2026-12-18", "p", "m", "worker", None, None, None, &Usage::default()).await.unwrap();
        // What an overflowed sum left before sums saturated, and other damage.
        s.db.write(|c| {
            c.execute("UPDATE usage_daily SET input = 1.0e19, output = -5, cached = 'x'", []).ctx("damage").map(drop)
        })
        .await
        .unwrap();
        let row = &s.usage_on("2026-12-18").await.unwrap()[0];
        assert_eq!((row.input, row.output, row.cached), (u64::try_from(i64::MAX).unwrap(), 0, 0));
    }

    #[tokio::test]
    async fn usage_by_role_adds_up_to_usage_by_provider_and_model() {
        let (_d, s) = store().await;
        let u = |input, output, cached| Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cached,
            ..Usage::default()
        };
        let day = "2026-12-18";
        s.add_usage(day, "deepseek", "flash", "overseer", None, None, None, &u(1000, 50, 800)).await.unwrap();
        s.add_usage(day, "deepseek", "flash", "plan", None, None, None, &u(2000, 70, 0)).await.unwrap();
        s.add_usage(day, "deepseek", "flash", "plan", None, None, None, &u(3000, 90, 2500)).await.unwrap();
        s.add_usage(day, "driftwood", "qwen", "worker", None, None, None, &u(9000, 400, 6000)).await.unwrap();
        s.add_usage(day, "driftwood", "qwen", "summary", None, None, None, &u(4000, 300, 0)).await.unwrap();
        s.add_usage("2026-12-19", "driftwood", "qwen", "worker", None, None, None, &u(1, 1, 1)).await.unwrap();
        let roles = s.usage_by_role_on(day).await.unwrap();
        let row = |provider: &str, model: &str, role: &str, requests, input, output, cached| RoleUsageRow {
            day: day.into(),
            provider: provider.into(),
            model: model.into(),
            role: role.into(),
            requests,
            input,
            output,
            cached,
        };
        assert_eq!(
            roles,
            [
                row("deepseek", "flash", "overseer", 1, 1000, 50, 800),
                row("deepseek", "flash", "plan", 2, 5000, 160, 2500),
                row("driftwood", "qwen", "summary", 1, 4000, 300, 0),
                row("driftwood", "qwen", "worker", 1, 9000, 400, 6000),
            ]
        );
        for total in s.usage_on(day).await.unwrap() {
            let mine: Vec<&RoleUsageRow> =
                roles.iter().filter(|r| r.provider == total.provider && r.model == total.model).collect();
            let sum = |f: fn(&RoleUsageRow) -> u64| mine.iter().map(|r| f(r)).sum::<u64>();
            assert_eq!(
                (sum(|r| r.requests), sum(|r| r.input), sum(|r| r.output), sum(|r| r.cached)),
                (total.requests, total.input, total.output, total.cached),
                "{}/{}",
                total.provider,
                total.model
            );
        }
    }

    #[tokio::test]
    async fn usage_by_role_is_capped_saturated_and_read_defensively() {
        let (_d, s) = store().await;
        let huge = Usage { input_tokens: u64::MAX, output_tokens: 7, ..Usage::default() };
        s.add_usage("2026-12-18", "p", "m", "worker", None, None, None, &huge).await.unwrap();
        let row = &s.usage_by_role_on("2026-12-18").await.unwrap()[0];
        assert_eq!((row.input, row.output), (MAX_REQUEST_TOKENS, 7), "one request counts at most the cap");
        let max = u64::try_from(i64::MAX).unwrap();
        s.db.write(move |c| c.execute("UPDATE usage_by_role SET input = ?1", [i64::MAX]).ctx("set").map(drop))
            .await
            .unwrap();
        s.add_usage("2026-12-18", "p", "m", "worker", None, None, None, &huge).await.unwrap();
        let row = &s.usage_by_role_on("2026-12-18").await.unwrap()[0];
        assert_eq!((row.requests, row.input, row.output), (2, max, 14), "the sum stops at i64::MAX");
        s.db.write(|c| {
            c.execute("UPDATE usage_by_role SET input = 1.0e19, output = -5, cached = 'x'", []).ctx("damage").map(drop)
        })
        .await
        .unwrap();
        let row = &s.usage_by_role_on("2026-12-18").await.unwrap()[0];
        assert_eq!((row.input, row.output, row.cached), (max, 0, 0));
    }

    #[tokio::test]
    async fn usage_by_project_leaves_out_only_what_no_project_made() {
        let (_d, s) = store().await;
        let u = Usage { input_tokens: 100, output_tokens: 20, reasoning_tokens: 5, cache_read_tokens: 60 };
        let (day, next) = ("2026-12-18", "2026-12-19");
        for (day, provider, role, project) in [
            (day, "deepseek", "overseer", Some("shop")),
            (day, "deepseek", "plan", Some("shop")),
            (day, "driftwood", "worker", Some("shop")),
            (day, "driftwood", "worker", Some("blog")),
            (day, "driftwood", "worker", None),
            (next, "driftwood", "worker", Some("blog")),
        ] {
            s.add_usage(day, provider, "m", role, project, None, None, &u).await.unwrap();
        }
        let row = |project: &str, provider: &str, n: u64| ProjectUsageRow {
            day: day.into(),
            provider: provider.into(),
            model: "m".into(),
            project: project.into(),
            requests: n,
            input: 100 * n,
            output: 20 * n,
            cached: 60 * n,
        };
        let day = s.usage_by_project_on(day).await.unwrap();
        assert_eq!(day, [row("blog", "driftwood", 1), row("shop", "deepseek", 2), row("shop", "driftwood", 1)]);
        assert_eq!(s.usage_by_project_on(next).await.unwrap().len(), 1);
        let all: u64 = s.usage_on("2026-12-18").await.unwrap().iter().map(|r| r.requests).sum();
        assert_eq!(all, 5, "the one no project made counts for the account");
    }

    #[tokio::test]
    async fn usage_by_key_adds_up_to_usage_by_provider_and_model() {
        let (_d, s) = store().await;
        let u = |input, output, cached| Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cached,
            ..Usage::default()
        };
        let day = "2026-12-18";
        // Two keys of one provider on different billing accounts, one legacy provider, and a
        // project that made two requests on the same key.
        s.add_usage(day, "p", "m", "worker", Some("shop"), Some("k1"), Some("acct-a"), &u(100, 10, 60)).await.unwrap();
        s.add_usage(day, "p", "m", "worker", Some("shop"), Some("k1"), Some("acct-a"), &u(200, 20, 0)).await.unwrap();
        s.add_usage(day, "p", "m", "plan", None, Some("k2"), Some("acct-b"), &u(300, 30, 100)).await.unwrap();
        s.add_usage(day, "legacy", "qwen", "worker", None, None, None, &u(400, 40, 0)).await.unwrap();
        s.add_usage("2026-12-19", "p", "m", "worker", None, Some("k1"), Some("acct-a"), &u(1, 1, 1)).await.unwrap();
        let row = |provider: &str,
                   key: &str,
                   account: &str,
                   model: &str,
                   role: &str,
                   project: &str,
                   requests: u64,
                   input: u64,
                   output: u64,
                   cached: u64| KeyUsageRow {
            day: day.into(),
            provider: provider.into(),
            key: key.into(),
            account: account.into(),
            model: model.into(),
            role: role.into(),
            project: project.into(),
            requests,
            input,
            output,
            cached,
        };
        let rows = s.usage_by_key_on(day).await.unwrap();
        assert_eq!(
            rows,
            [
                row("legacy", "", "", "qwen", "worker", "", 1, 400, 40, 0),
                row("p", "k1", "acct-a", "m", "worker", "shop", 2, 300, 30, 60),
                row("p", "k2", "acct-b", "m", "plan", "", 1, 300, 30, 100),
            ]
        );
        assert_eq!(s.usage_by_key_on("2026-12-19").await.unwrap().len(), 1);
        assert!(s.usage_by_key_on("2026-12-20").await.unwrap().is_empty());
        for total in s.usage_on(day).await.unwrap() {
            let mine: Vec<&KeyUsageRow> =
                rows.iter().filter(|r| r.provider == total.provider && r.model == total.model).collect();
            let sum = |f: fn(&KeyUsageRow) -> u64| mine.iter().map(|r| f(r)).sum::<u64>();
            assert_eq!(
                (sum(|r| r.requests), sum(|r| r.input), sum(|r| r.output), sum(|r| r.cached)),
                (total.requests, total.input, total.output, total.cached),
                "{}/{}",
                total.provider,
                total.model
            );
        }
    }

    #[tokio::test]
    async fn usage_by_key_is_capped_saturated_and_read_defensively() {
        let (_d, s) = store().await;
        let huge = Usage { input_tokens: u64::MAX, output_tokens: 7, ..Usage::default() };
        s.add_usage("2026-12-18", "p", "m", "worker", None, Some("k1"), Some("acct"), &huge).await.unwrap();
        let row = &s.usage_by_key_on("2026-12-18").await.unwrap()[0];
        assert_eq!((row.input, row.output), (MAX_REQUEST_TOKENS, 7), "one request counts at most the cap");
        let max = u64::try_from(i64::MAX).unwrap();
        s.db.write(move |c| c.execute("UPDATE usage_by_key SET input = ?1", [i64::MAX]).ctx("set").map(drop))
            .await
            .unwrap();
        s.add_usage("2026-12-18", "p", "m", "worker", None, Some("k1"), Some("acct"), &huge).await.unwrap();
        let row = &s.usage_by_key_on("2026-12-18").await.unwrap()[0];
        assert_eq!((row.requests, row.input, row.output), (2, max, 14), "the sum stops at i64::MAX");
        s.db.write(|c| {
            c.execute("UPDATE usage_by_key SET input = 1.0e19, output = -5, cached = 'x'", []).ctx("damage").map(drop)
        })
        .await
        .unwrap();
        let row = &s.usage_by_key_on("2026-12-18").await.unwrap()[0];
        assert_eq!((row.input, row.output, row.cached), (max, 0, 0));
    }
}
