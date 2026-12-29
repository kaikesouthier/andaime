//! Merges what waits, runs the project's checks on it, and finds who is at fault when one fails.

use super::worker::Merged;
use super::{BRANCHES, COMMIT, Group, LandError, Lander, Member};
use crate::git::MAIN;
use crate::run::gate::env;
use crate::run::repo::{self, REPO_TIMEOUT, first_line, new_ulid, shell_input, short_commit};
use crate::run::{Check, RunEvent};
use andaime_store::{NewExec, now_ms};
use serde_json::Value;

/// The most tasks in one group.
const GROUP: usize = 20;

/// A check that failed: what it says of the group, the check, and its output.
struct Red<'c> {
    why: String,
    check: &'c Check,
    output: String,
}

impl Lander {
    /// Merges the branches of the longest waiting tasks and runs the project's checks on the
    /// result. Tasks that do not fit go to the gate; `None` when none is left.
    pub(super) async fn check(&mut self, waiting: &[(String, i64)]) -> Result<Option<Group>, LandError> {
        self.suspects.retain(|s| waiting.iter().any(|(id, _)| id == s));
        if let [last] = self.suspects.as_slice() {
            self.to_gate(last, "the project's checks failed with it and passed without it").await?;
            self.suspects.clear();
            return Ok(None);
        }
        let most = if self.suspects.is_empty() { GROUP } else { self.suspects.len().div_ceil(2) };
        let next = waiting.iter().filter(|(id, _)| self.suspects.is_empty() || self.suspects.contains(id)).take(most);
        let next: Vec<(String, i64)> = next.cloned().collect();
        let (worker, dir) = (self.worker().await?, self.new_dir());
        let group = self.check_in(&worker, &dir, &next).await;
        if !matches!(group, Ok(Some(_))) {
            self.clean(&worker, &dir).await;
        }
        group
    }

    /// [`Self::check`] of the tasks `next`, in the folder `dir` of `worker`.
    async fn check_in(&mut self, worker: &str, dir: &str, next: &[(String, i64)]) -> Result<Option<Group>, LandError> {
        let ctx = &self.ctx;
        let mut group: Option<Group> = None;
        for (id, since) in next {
            let Some(task) = ctx.store.task(id).await? else { continue };
            let branch = repo::task_branch(&task);
            let step = format!("{BRANCHES}{}", new_ulid());
            let into = group.as_ref().map_or(MAIN, |g| g.branch.as_str());
            let title = format!("Merge {branch}: {}", task.title);
            let (base, head, commit) = match self.merge((worker, dir), &branch, into, &step, &title).await? {
                Merged::Commit { base, head, commit } => (base, head, commit),
                Merged::Conflicts(why) => {
                    self.to_gate(id, &why).await?;
                    continue;
                }
            };
            let looked_at = task.data.result.as_ref().and_then(|r| r.get(COMMIT)).and_then(Value::as_str);
            if looked_at != Some(head.as_str()) {
                self.to_gate(id, "its branch changed after it finished").await?;
                // The folder has what nobody looked through now: start again without it.
                return Ok(None);
            }
            let g = group.get_or_insert_with(|| Group {
                members: Vec::new(),
                base: base.clone(),
                commit: base.clone(),
                branch: MAIN.to_owned(),
                worker: worker.to_owned(),
                dir: dir.to_owned(),
                since: *since,
            });
            g.members.push(Member { id: id.clone(), branch, head });
            if g.branch == MAIN {
                // Nothing new so far, so this one was merged onto main itself.
                (g.base, g.commit) = (base.clone(), base.clone());
            }
            if commit != base {
                (g.commit, g.branch) = (commit, step);
            }
        }
        let Some(group) = group else { return Ok(None) };
        if group.commit != group.base
            && let Some(red) = self.red_check(worker, dir, &ctx.settings.checks).await?
        {
            // With suspects, main has passed this check already.
            let named = self.named(&group, &red).await?;
            if named.is_empty() && self.suspects.is_empty() && self.fails_on(&group.base, worker, red.check).await? {
                let main = short_commit(&group.base);
                tracing::warn!(check = %red.check.name, %main, "main fails a check by itself; the research waits");
                self.red_main = Some((group.base.clone(), now_ms()));
                return Ok(None);
            }
            self.suspects = self.blame(&group, &red.why, named).await?;
            // The next pass goes on at once.
            self.ctx.emit(RunEvent::Gate);
            return Ok(None);
        }
        self.suspects.retain(|s| group.members.iter().all(|m| m.id != *s));
        Ok(Some(group))
    }

    /// The members whose files a failed check's output names, with why each is at fault. None when
    /// it names more than half of them: a check that lists every file it looks at blames nobody.
    async fn named<'g>(&self, group: &'g Group, red: &Red<'_>) -> Result<Vec<(&'g Member, String)>, LandError> {
        let mut named = Vec::new();
        for m in &group.members {
            let files = self.ctx.repos.changed_files(&self.ctx.settings.project, &group.base, &m.head).await?;
            if let Some(file) = files.into_iter().find(|f| red.output.contains(f.as_str())) {
                named.push((m, format!("{}, and it names {file}", red.why)));
            }
        }
        named.truncate(if named.len() > group.members.len().div_ceil(2) { 0 } else { named.len() });
        Ok(named)
    }

    /// Sends the tasks at fault for a failed check to the gate, if it is clear which they are.
    /// Returns those to look among otherwise.
    async fn blame(&self, group: &Group, why: &str, named: Vec<(&Member, String)>) -> Result<Vec<String>, LandError> {
        if named.is_empty() {
            if let [only] = group.members.as_slice() {
                self.to_gate(&only.id, why).await?;
                return Ok(Vec::new());
            }
            return Ok(group.members.iter().map(|m| m.id.clone()).collect());
        }
        for (m, why) in named {
            self.to_gate(&m.id, &why).await?;
        }
        Ok(Vec::new())
    }

    /// Whether `check` fails on `main` by itself. A main that cannot be checked now counts as good:
    /// then the documents are looked at one by one, as if it were.
    async fn fails_on(&self, main: &str, worker: &str, check: &Check) -> Result<bool, LandError> {
        let dir = self.new_dir();
        let input = repo::checkout_commit_input(&self.ctx.settings.project, &dir, main);
        let secs = u32::try_from(REPO_TIMEOUT.as_secs()).unwrap_or(u32::MAX);
        let lander = self.ctx.names.lander();
        let exec = repo::repo_exec(format!("{lander}.{}", new_ulid()), worker, input, secs, &lander);
        let there = repo::run(self.link.as_ref(), exec, None, &self.ctx.shutdown).await;
        let red = match there {
            Ok(_) => self.red_check(worker, &dir, std::slice::from_ref(check)).await.map(|red| red.is_some()),
            Err(e) => {
                tracing::warn!(worker, error = %e, "could not check main by itself for the research that waits");
                Ok(false)
            }
        };
        self.clean(worker, &dir).await;
        red
    }

    /// Runs `checks` in the checkout `dir` of `worker`. Returns the first that failed, if one did.
    async fn red_check<'c>(&self, worker: &str, dir: &str, checks: &'c [Check]) -> Result<Option<Red<'c>>, LandError> {
        let sandbox = self.sandbox(worker, dir)?;
        let lander = self.ctx.names.lander();
        for check in checks {
            let (input, time) = shell_input(&check.command, check.timeout_secs);
            let exec = NewExec {
                id: Some(format!("{lander}.{}", new_ulid())),
                worker_id: worker.to_owned(),
                tool: "shell".into(),
                input,
                cwd: Some(dir.to_owned()),
                timeout_secs: u32::try_from(time.as_secs()).unwrap_or(check.timeout_secs),
                requested_by: lander.clone(),
            };
            let out = self.link.run(exec, sandbox.clone(), &self.ctx.shutdown).await;
            let out = out.map_err(|e| LandError::Worker(format!("check `{}` got no result: {e}", check.name)))?;
            if let Some(env::NoTools::Unavailable(why)) = env::no_tools(&out) {
                return Err(LandError::Worker(format!("{worker} has not the declared tools: {}", first_line(&why))));
            }
            let why = match out.metadata.get("exit_code").and_then(Value::as_i64) {
                Some(0) if !out.is_error => continue,
                Some(code) => format!("check `{}` exited with {code} on it", check.name),
                None => format!("check `{}` did not run to its end on it", check.name),
            };
            return Ok(Some(Red { why, check, output: out.content }));
        }
        Ok(None)
    }
}
