//! What one check or done-test runs, and what its pass is remembered by. The preflight of a `finish` and the gate
//! after it have to agree on that to the letter: otherwise the gate runs again what the preflight saw pass.

use super::env;
use crate::run::repo::{DONE_TEST_TIMEOUT_SECS, normalized_timeout};
use crate::run::{CacheMode, Check, RunCtx};
use andaime_store::{CheckKey, EnvIdentity, GateCheck};

/// One command that has to pass.
pub(in crate::run) struct Job {
    pub(in crate::run) name: String,
    pub(in crate::run) command: String,
    /// The configured timeout clamped to the worker shell's maximum (also the cache key's).
    pub(in crate::run) timeout_secs: u32,
    /// The cache slot: `check:<name>`, `done-test` or `project-test`.
    pub(in crate::run) slot: String,
    /// Whether its pass is remembered.
    pub(in crate::run) cacheable: bool,
}

impl Job {
    /// A check of the project. With `cache_on` its pass is remembered, unless the check itself says no.
    pub(in crate::run) fn check(check: &Check, cache_on: bool) -> Self {
        Self {
            name: check.name.clone(),
            command: check.command.clone(),
            timeout_secs: normalized_timeout(check.timeout_secs),
            slot: format!("check:{}", check.name),
            cacheable: cache_on && check.cache != Some(CacheMode::Off),
        }
    }

    /// A task's own done-test. Whoever wrote the task may have left blanks around it: they are no part of it.
    pub(in crate::run) fn done_test(command: &str, cache_on: bool) -> Self {
        Self::test("done-test", command.trim(), cache_on)
    }

    /// The project's done-test.
    pub(in crate::run) fn project_test(command: &str, cache_on: bool) -> Self {
        Self::test("project-test", command, cache_on)
    }

    fn test(name: &str, command: &str, cache_on: bool) -> Self {
        Self {
            name: name.to_owned(),
            command: command.to_owned(),
            timeout_secs: normalized_timeout(DONE_TEST_TIMEOUT_SECS),
            slot: name.to_owned(),
            cacheable: cache_on,
        }
    }

    /// How it is shown before it runs.
    pub(in crate::run) fn queued(&self) -> GateCheck {
        GateCheck { name: self.name.clone(), state: "queued".into(), ..GateCheck::default() }
    }

    /// What its pass on `tree`, which was made on `base`, is remembered by.
    pub(in crate::run) fn key(&self, ctx: &RunCtx, tree: &str, base: &str, env: &EnvIdentity) -> CheckKey {
        let (project, slot) = (&ctx.settings.project, self.slot.clone());
        env::check_key(ctx.run_id, project, slot, tree, base, &self.command, self.timeout_secs, env)
    }
}
