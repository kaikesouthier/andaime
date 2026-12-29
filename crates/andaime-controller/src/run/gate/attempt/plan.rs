//! What an attempt runs, and in what order: the project's checks and the task's done-test.

use super::AttemptOutcome;
use super::notes::persist_checks;
use super::site::Site;
use super::step::GateStep;
use super::verdict::set;
use crate::run::gate::job::Job;
use crate::run::gate::{failure, groups, lately};
use andaime_store::GateCheck;

/// Whether the task's own done-test runs before the configured project checks and the audit: it is
/// cheap. One that is a project check too is not, so it runs beside the audit, before the others.
/// Order is a scheduling choice only: every check still runs on the same exact merge tree for a
/// passing attempt. Integration request: expose `[project.gate] done_test_first` (recommended true,
/// compatibility default false per the hardening plan).
const DONE_TEST_FIRST: bool = true;

/// The checks of an attempt as they are shown, and the steps that fill them in.
pub(super) struct Planned {
    pub(super) checks: Vec<GateCheck>,
    steps: Vec<GateStep>,
    /// Where the task's done-test is shown, if it has one.
    done_index: Option<usize>,
    /// The configured check that is the task's done-test too.
    matching_check: Option<usize>,
}

/// The steps in the order they run in.
pub(super) struct Queue {
    pub(super) steps: Vec<GateStep>,
    /// Which of them still run. Those of the checks that are left to the group are not among them.
    pub(super) order: Vec<usize>,
    /// Whether the first of them runs by itself, before everything else.
    alone: bool,
    /// Whether something is left to the group, which then runs the project's done-test too.
    pub(super) leaves: bool,
}

impl Planned {
    /// Everything the task has to pass.
    pub(super) fn of(site: &Site<'_>) -> Self {
        // Build the checks in their configured display order (checks..., done-test) and the steps
        // in execution order. A done-test identical to a configured check is deduplicated: the
        // configured check runs once and its result also answers the task's done-test. Either one
        // identical to the project's done-test answers that as well (`is_project_test`).
        let (settings, cache_on) = (&site.attempt.ctx.settings, site.env.cache_on);
        let done_test = Some(site.attempt.task.data.done_test.trim()).filter(|cmd| !cmd.is_empty());
        let is_project_test = |cmd: &str| project_test(site).is_some_and(|project| project.trim() == cmd.trim());
        let matching_check = done_test.and_then(|cmd| settings.checks.iter().position(|c| c.command.trim() == cmd));
        let n_checks = settings.checks.len();
        let done_index = done_test.map(|_| n_checks);
        let mut steps: Vec<GateStep> = Vec::with_capacity(n_checks + 1);
        for (i, check) in settings.checks.iter().enumerate() {
            let serves_done = matching_check == Some(i);
            steps.push(GateStep {
                job: Job::check(check, cache_on),
                is_check: true,
                is_done_test: serves_done,
                is_project_test: is_project_test(&check.command),
                check_index: i,
                done_check_index: if serves_done { done_index } else { None },
                step_index: i,
                sieve: None,
            });
        }
        let mut checks: Vec<GateCheck> = steps.iter().map(|step| step.job.queued()).collect();
        if let Some(cmd) = done_test {
            let job = Job::done_test(cmd, cache_on);
            checks.push(job.queued());
            if matching_check.is_none() {
                steps.push(GateStep {
                    job,
                    is_check: false,
                    is_done_test: true,
                    is_project_test: is_project_test(cmd),
                    check_index: n_checks,
                    done_check_index: None,
                    step_index: n_checks,
                    sieve: None,
                });
            }
        }
        Self { checks, steps, done_index, matching_check }
    }

    /// Rejects a placeholder/no-op task done-test before any expensive project check runs. It is
    /// a packet fault, never charged to the task's send-back budget.
    pub(super) async fn refuse_noop(&mut self, site: &Site<'_>) -> Result<(), AttemptOutcome> {
        let command = site.attempt.task.data.done_test.trim();
        let Some(done) = self.done_index.filter(|_| self.matching_check.is_none()) else { return Ok(()) };
        let Some(why) = failure::noop_done_test(command) else { return Ok(()) };
        let reason = format!("The task's done-test is not a real test: {why}. Command: `{command}`");
        set(&mut self.checks, done, "fail", reason.clone(), false, Some(0));
        persist_checks(site.attempt.ctx, site.attempt.row.id, &self.checks).await?;
        let checks = std::mem::take(&mut self.checks);
        Err(AttemptOutcome::SentBack { checks, reason, cause: "packet_noop_done_test" })
    }

    /// Puts the steps in their order, without those of the checks that are left to the group.
    pub(super) async fn queued(mut self, site: &Site<'_>) -> (Queue, Vec<GateCheck>) {
        let mut order: Vec<usize> = (0..self.steps.len()).collect();
        if DONE_TEST_FIRST && self.done_index.is_some() {
            let done_pos = self.matching_check.unwrap_or(self.steps.len().saturating_sub(1));
            order.retain(|i| *i != done_pos);
            order.insert(0, done_pos);
        }
        let leaves = groups::check_long(site.attempt.ctx).await && self.leave_long(site, &mut order).await;
        let alone = DONE_TEST_FIRST && self.done_index.is_some() && self.matching_check.is_none();
        (Queue { steps: self.steps, order, alone, leaves }, self.checks)
    }

    /// Leaves the long checks to the group, and says whether there are such. Of these runs what failed lately, if
    /// that can be told.
    async fn leave_long(&mut self, site: &Site<'_>, order: &mut Vec<usize>) -> bool {
        let ctx = site.attempt.ctx;
        let all = &ctx.settings.checks;
        let long = |i: &mut usize| all.get(*i).is_some_and(crate::run::Check::long);
        let left: Vec<usize> = order.extract_if(.., long).collect();
        for &i in &left {
            let done = self.steps.get(i).and_then(|step| step.done_check_index);
            for i in [Some(i), done].into_iter().flatten() {
                set(&mut self.checks, i, "queued", groups::LEFT.to_owned(), false, None);
            }
            let Some(check) = all.get(i) else { continue };
            let Some(command) = lately::first(ctx, check, &site.on.commit).await else { continue };
            order.push(self.steps.len());
            self.steps.push(GateStep {
                job: Job { command, ..Job::check(check, site.env.cache_on) },
                is_check: true,
                is_done_test: false,
                is_project_test: false,
                check_index: i,
                done_check_index: None,
                step_index: all.len().saturating_add(1).saturating_add(i),
                sieve: Some(check.command.clone()),
            });
        }
        !left.is_empty()
    }
}

/// The project's done-test, if it has one.
pub(super) fn project_test<'a>(site: &'a Site<'_>) -> Option<&'a str> {
    site.attempt.ctx.settings.done_test.as_deref().filter(|cmd| !cmd.trim().is_empty())
}

impl Queue {
    /// Takes the task's own done-test out, if it runs alone: so an invalid command or a failing cheap test costs
    /// milliseconds instead of the full CI.
    pub(super) fn first_alone(&mut self) -> Option<&GateStep> {
        if !self.alone || self.order.is_empty() {
            return None;
        }
        let first = self.order.remove(0);
        self.steps.get(first)
    }

    /// Puts what is in `slow` and takes minutes last. It waits for the auditor: half of the work comes back, and a
    /// worker did nothing else for it.
    pub(super) fn slow_last(&mut self, slow: &[String]) {
        let Self { steps, order, .. } = self;
        order.sort_by_key(|i| steps.get(*i).is_some_and(|step| step.takes_minutes(slow)));
    }

    /// What still runs, in its order.
    pub(super) fn left(&self) -> impl Iterator<Item = &GateStep> {
        self.order.iter().filter_map(|i| self.steps.get(*i))
    }

    /// The names of all checks, for the auditor.
    pub(super) fn names(&self) -> Vec<String> {
        self.steps.iter().filter(|s| s.sieve.is_none()).map(|s| s.job.name.clone()).collect()
    }
}
