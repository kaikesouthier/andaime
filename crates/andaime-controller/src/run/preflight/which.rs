//! What a preflight runs: the checks opted in for `finish`, and the task's done-test.

use super::site::Site;
use crate::run::gate::job::Job;
use crate::run::pages::globs;
use crate::run::{Check, RunSettings};

/// One check of a preflight, or the task's done-test.
pub(super) struct Step {
    pub(super) job: Job,
    /// Its number in exec ids: the gate's, or one after those.
    pub(super) index: usize,
    pub(super) is_done_test: bool,
}

/// Whether `finish` runs a task's `done_test`.
pub(in crate::run) fn runs_done_test(settings: &RunSettings, done_test: &str) -> bool {
    settings.gate.pre_gate_done_test && !done_test.trim().is_empty() && !settings.left_to_the_gate(done_test)
}

/// Whether `check` has nothing to say about a change of the files `changed`.
fn all_ignored(check: &Check, changed: &[String]) -> bool {
    if check.ignore.is_empty() || changed.is_empty() {
        return false;
    }
    // The configuration was read with the same patterns, so they are good.
    globs(check.ignore.iter().map(String::as_str)).is_ok_and(|ignored| changed.iter().all(|f| ignored.is_match(f)))
}

/// What is to run on the commit, in its order.
pub(super) async fn steps(site: &Site<'_>, cache_on: bool) -> Vec<Step> {
    let settings = &site.ctx.settings;
    let of_gate = settings.checks.iter().enumerate().filter(|(_, c)| c.pre_gate);
    // The done-test has the number after the gate's checks.
    let at_finish = (settings.checks.len() + 1..).zip(&settings.gate.at_finish);
    let candidates: Vec<(usize, &Check)> = of_gate.chain(at_finish).collect();
    let changed =
        if candidates.iter().any(|(_, c)| !c.ignore.is_empty()) { changed_files(site).await } else { Vec::new() };
    let asked = candidates.into_iter().filter(|(_, c)| !all_ignored(c, &changed));
    let mut steps: Vec<Step> =
        asked.map(|(index, c)| Step { job: Job::check(c, cache_on), index, is_done_test: false }).collect();
    let done_test = &site.ask.data.done_test;
    if runs_done_test(settings, done_test) {
        let (job, index) = (Job::done_test(done_test, cache_on), settings.checks.len());
        steps.push(Step { job, index, is_done_test: true });
    }
    steps
}

/// The files that the commit changes. None are named where nobody can tell: then every check runs.
async fn changed_files(site: &Site<'_>) -> Vec<String> {
    let changed = site.ctx.repos.changed_files(&site.ctx.settings.project, &site.base, site.ask.sha).await;
    changed.unwrap_or_else(|error| {
        tracing::warn!(task = site.ask.task_id, %error, "could not list the changed files; every check runs");
        Vec::new()
    })
}
