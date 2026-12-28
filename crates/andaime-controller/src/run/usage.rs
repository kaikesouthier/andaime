//! Today's usage per role, for `andaime status` and the Providers page: the store's
//! `usage_by_role` rows of the UTC day, added up per role over every provider and model the role
//! used, with what they cost where the provider has prices. And the same per project, from
//! `usage_by_project`.

use crate::config::{Config, Prices};
use crate::run::budget::{dollars, utc_day};
use andaime_core::{Usage, UsageRole};
use andaime_store::{ProjectUsageRow, RoleUsageRow, Store, StoreError, now_ms};
use serde::Serialize;
use std::collections::BTreeMap;

/// One role's tokens today (UTC), over every provider and model it used.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RoleUsage {
    /// A [`UsageRole`]'s name; a name this build does not know is kept as it was stored.
    pub role: String,
    pub requests: u64,
    /// Prompt tokens, cached ones included.
    pub input: u64,
    /// Of `input`, the tokens served from the provider's cache.
    pub cached: u64,
    /// Completion tokens, reasoning included.
    pub output: u64,
    /// What its requests to providers with prices cost, in dollars; `None` when none of its
    /// providers has prices. Requests to the others are not in it.
    pub dollars: Option<f64>,
}

/// One project's tokens today (UTC), over every provider it used.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProjectUsage {
    pub project: String,
    pub requests: u64,
    /// Prompt tokens, cached ones included.
    pub input: u64,
    /// Of `input`, the tokens served from the provider's cache.
    pub cached: u64,
    /// Completion tokens, reasoning included.
    pub output: u64,
    /// As [`RoleUsage::dollars`].
    pub dollars: Option<f64>,
}

/// Every project's usage on the current UTC day, by name. Projects that used nothing today are left
/// out.
///
/// # Errors
/// The store failed.
pub async fn projects_today(store: &Store, config: &Config) -> Result<Vec<ProjectUsage>, StoreError> {
    Ok(by_project(&store.usage_by_project_on(&utc_day(now_ms())).await?, config))
}

/// `rows` added up per project, by name, each priced at its provider's prices in `config`.
fn by_project(rows: &[ProjectUsageRow], config: &Config) -> Vec<ProjectUsage> {
    let mut projects: BTreeMap<&str, ProjectUsage> = BTreeMap::new();
    for row in rows {
        let project = projects
            .entry(&row.project)
            .or_insert_with(|| ProjectUsage { project: row.project.clone(), ..ProjectUsage::default() });
        project.requests = project.requests.saturating_add(row.requests);
        project.input = project.input.saturating_add(row.input);
        project.cached = project.cached.saturating_add(row.cached);
        project.output = project.output.saturating_add(row.output);
        if let Some(prices) = config.providers.get(&row.provider).and_then(|p| p.prices) {
            let usage = Usage {
                input_tokens: row.input,
                output_tokens: row.output,
                reasoning_tokens: 0,
                cache_read_tokens: row.cached,
            };
            project.dollars = Some(project.dollars.unwrap_or(0.0) + dollars(&prices, &usage));
        }
    }
    projects.into_values().collect()
}

/// Every role's usage on the current UTC day, in [`UsageRole::ALL`]'s order; a role name this
/// build does not know comes after, by name. Roles that used nothing today are left out.
///
/// # Errors
/// The store failed.
pub async fn today(store: &Store, config: &Config) -> Result<Vec<RoleUsage>, StoreError> {
    let rows = store.usage_by_role_on(&utc_day(now_ms())).await?;
    Ok(by_role(&rows, |provider| config.providers.get(provider).and_then(|p| p.prices)))
}

/// `rows` added up per role, each priced at `prices` of its provider.
fn by_role(rows: &[RoleUsageRow], prices: impl Fn(&str) -> Option<Prices>) -> Vec<RoleUsage> {
    // Known roles in their order, then the names this build does not know.
    let mut roles: BTreeMap<(bool, Option<UsageRole>, &str), RoleUsage> = BTreeMap::new();
    for row in rows {
        let known = UsageRole::from_name(&row.role);
        let role = roles
            .entry((known.is_none(), known, row.role.as_str()))
            .or_insert_with(|| RoleUsage { role: row.role.clone(), ..RoleUsage::default() });
        role.requests = role.requests.saturating_add(row.requests);
        role.input = role.input.saturating_add(row.input);
        role.cached = role.cached.saturating_add(row.cached);
        role.output = role.output.saturating_add(row.output);
        if let Some(prices) = prices(&row.provider) {
            let usage = Usage {
                input_tokens: row.input,
                output_tokens: row.output,
                reasoning_tokens: 0,
                cache_read_tokens: row.cached,
            };
            role.dollars = Some(role.dollars.unwrap_or(0.0) + dollars(&prices, &usage));
        }
    }
    roles.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(provider: &str, role: &str, requests: u64, input: u64, cached: u64, output: u64) -> RoleUsageRow {
        RoleUsageRow {
            day: "2026-12-18".into(),
            provider: provider.into(),
            model: format!("{provider}-model"),
            role: role.into(),
            requests,
            input,
            output,
            cached,
        }
    }

    /// DeepSeek's prices; the bulk provider has none.
    fn prices(provider: &str) -> Option<Prices> {
        (provider == "deepseek").then_some(Prices { input_cache_hit: 0.1, input_cache_miss: 1.0, output: 2.0 })
    }

    #[test]
    fn roles_add_up_over_providers_in_a_fixed_order() {
        let rows = [
            row("bulk", "worker", 800, 40_000_000, 30_000_000, 2_000_000),
            row("deepseek", "plan", 2, 1_000_000, 500_000, 100_000),
            row("deepseek", "overseer", 4, 2_000_000, 2_000_000, 0),
            row("bulk", "plan", 1, 100, 0, 10),
            row("bulk", "zeta", 1, 1, 0, 1),
            row("bulk", "alpha", 1, 1, 0, 1),
            row("bulk", "summary", 3, 9_000, 0, 900),
        ];
        let got = by_role(&rows, prices);
        let names: Vec<&str> = got.iter().map(|r| r.role.as_str()).collect();
        assert_eq!(names, ["overseer", "plan", "worker", "summary", "alpha", "zeta"]);
        let plan = &got[1];
        assert_eq!((plan.requests, plan.input, plan.cached, plan.output), (3, 1_000_100, 500_000, 100_010));
        // Its DeepSeek part only: 0.5M cached at $0.1, 0.5M missed at $1, 0.1M out at $2.
        let expected = 0.05 + 0.5 + 0.2;
        assert!((plan.dollars.unwrap() - expected).abs() < 1e-9, "{:?}", plan.dollars);
        assert!((got[0].dollars.unwrap() - 0.2).abs() < 1e-9, "all cached: {:?}", got[0].dollars);
        assert_eq!(got[2].dollars, None, "the bulk provider has no prices");
    }

    #[test]
    fn sums_saturate() {
        let rows = [row("bulk", "worker", u64::MAX, u64::MAX, 0, 1), row("bulk", "worker", 1, 1, 0, 1)];
        let got = by_role(&rows, prices);
        assert_eq!((got[0].requests, got[0].input, got[0].output), (u64::MAX, u64::MAX, 2));
    }

    #[test]
    fn nothing_used_is_no_rows() {
        assert!(by_role(&[], prices).is_empty());
    }
}
