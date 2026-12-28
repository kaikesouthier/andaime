//! Puts the documents of ended research on main, without a gate attempt for each.
//!
//! A research task whose branch changes only documents under `docs/`, inside its declared files,
//! waits in state `gate` with no gate entry (`Store::hold_research`). `finish` looked through
//! them first ([`inspect`]): plain text files, not too large, nothing that looks like a key.
//! Everything else goes through the merge gate as usual.
//!
//! What waits is landed together, in two steps:
//!
//! 1. **Check.** The branches are merged one after another on a worker, and the project's checks
//!    run once on the result: a project may keep an index of its documents that its CI compares
//!    with the files, and a red main would stop every task. If they fail, only the task at fault
//!    goes through the gate, which tells its agent what is wrong: the one whose file the output
//!    names, or else the one that is left after halving the group until it is found. This starts
//!    at once while the gate has nothing to do, and else after [`GROUP_WAIT_MS`], so one run
//!    serves many tasks. The checks run as the gate runs them: in the checkout's own sandbox, with
//!    the tools the repository declares. When main fails the same check without them, none of them
//!    is at fault, and they wait until main moves.
//! 2. **Land.** Where what passed the gate stays passed ([`pooled`]), documents land at once: a
//!    batch that is checked meanwhile is carried over to the new main. Without that, every running
//!    gate attempt built on main loses its CI when main moves, so it moves only while there is
//!    none: when the gate has nothing running, or right after a gate landing, when the attempts
//!    left are stale already and the next one is not built yet ([`may_land`]). If no such moment
//!    comes in [`LAND_BY_MS`], it moves anyway. A group whose main moved since its check is merged
//!    onto the new main with one call, so it is fast enough for that moment.

use crate::git::{GitError, MAIN};
use crate::run::gate::{GateControl, GateError, env, land_if_main_at, pooled, settle};
use crate::run::host::WorkerLink;
use crate::run::repo::{self, REPO_TIMEOUT, RepoRunError, first_line, new_ulid, shell_input, short_commit};
use crate::run::{Check, RunCtx, RunEvent, run_paused};
use crate::sandbox::sandboxes;
use andaime_proto::Sandbox;
use andaime_store::{Level, NewEvent, NewExec, StoreError, now_ms};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

/// The key in a research task's result of the commit `finish` looked through.
pub(in crate::run) const COMMIT: &str = "commit";
/// The largest patch of one research task that lands without the gate: what one `repo diff`
/// answers, so all of it was looked through.
pub(in crate::run) const MAX_PATCH_BYTES: usize = 40 * 1024;
/// The documents and data files that may land without the gate.
const EXTENSIONS: [&str; 9] = ["md", "txt", "json", "jsonl", "csv", "tsv", "yaml", "yml", "toml"];
/// How long the first task of a group waits for others while the gate works.
const GROUP_WAIT_MS: i64 = 5 * 60 * 1_000;
/// After how long a group lands even though that costs the running gate attempts their CI.
const LAND_BY_MS: i64 = 15 * 60 * 1_000;
/// After how long a task goes to the gate because no worker could check its group.
const GIVE_UP_MS: i64 = 60 * 60 * 1_000;
/// How long a main that fails a check is left alone, if it does not move before that.
const RED_MAIN_MS: i64 = 30 * 60 * 1_000;
/// The most tasks in one group.
const GROUP: usize = 20;
/// How often the lander looks when no gate event wakes it.
const SWEEP: Duration = Duration::from_secs(30);
/// How the lander's branches start.
const BRANCHES: &str = "gate/research.";

/// What a look through a research task's files found.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::run) enum Finding {
    /// They may land without the gate.
    Plain,
    /// The file and line that look like they hold a secret; never the secret.
    Secret(String),
    /// They need the gate; with why.
    Unfit(String),
}

/// Whether `files` are all documents under `docs/`.
pub(in crate::run) fn documents_only(files: &[String]) -> bool {
    !files.is_empty()
        && files.iter().all(|f| {
            f.starts_with("docs/")
                && !f.split('/').any(|part| part.is_empty() || part.starts_with('.'))
                && f.rsplit_once('.').is_some_and(|(_, ext)| EXTENSIONS.contains(&ext))
        })
}

/// Reads a `repo diff` answer about a research task's files.
pub(in crate::run) fn inspect(diff: &Value) -> Finding {
    let Some(patch) = diff.get("patch").and_then(Value::as_str) else {
        return Finding::Unfit("the worker's diff has no patch".into());
    };
    if diff.get("truncated").and_then(Value::as_bool) != Some(false) {
        return Finding::Unfit(format!("they change more than {MAX_PATCH_BYTES} bytes"));
    }
    let (mut file, mut line, mut in_hunk) = ("", 0_u64, false);
    for text in patch.lines() {
        if text.starts_with("diff --git ") {
            (file, in_hunk) = ("", false);
        } else if let Some(hunk) = text.strip_prefix("@@ ") {
            in_hunk = true;
            let start = hunk.split_once('+').and_then(|(_, new)| new.split([',', ' ']).next());
            line = start.and_then(|n| n.parse().ok()).unwrap_or(0);
        } else if in_hunk {
            if let Some(added) = text.strip_prefix('+') {
                if has_secret(added) {
                    return Finding::Secret(format!("{file} line {line}"));
                }
                line += 1;
            } else if text.starts_with(' ') {
                line += 1;
            }
        } else if let Some(path) = text.strip_prefix("+++ b/") {
            file = path;
        } else if text.starts_with("Binary files ") || text.starts_with("GIT binary patch") {
            return Finding::Unfit("one of them is not text".into());
        } else if let Some(mode) = text.strip_prefix("new file mode ").or_else(|| text.strip_prefix("new mode "))
            && mode.trim() != "100644"
        {
            // A symlink, a submodule or a program.
            return Finding::Unfit(format!("one of them is not a plain file (mode {})", mode.trim()));
        }
    }
    Finding::Plain
}

/// How well-known keys and tokens start, and how many more characters of a key must follow.
const KEYS: [(&str, usize); 14] = [
    ("AKIA", 16),
    ("ASIA", 16),
    ("AIza", 30),
    ("ghp_", 30),
    ("gho_", 30),
    ("ghs_", 30),
    ("github_pat_", 30),
    ("glpat-", 20),
    ("sk-", 20),
    ("sk_live_", 20),
    ("rk_live_", 20),
    ("xoxb-", 20),
    ("xoxp-", 20),
    ("eyJhbGciOi", 40),
];

/// Whether a line looks like it holds a private key or a token.
fn has_secret(line: &str) -> bool {
    if line.contains("PRIVATE KEY-----") {
        return true;
    }
    let of_key = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    line.split(|c: char| !of_key(c)).any(|word| {
        KEYS.iter().any(|(start, more)| {
            word.strip_prefix(start).is_some_and(|rest| {
                // `sk-your-key-goes-here` is an example; a key has digits.
                rest.len() >= *more && rest.bytes().any(|b| b.is_ascii_digit())
            })
        })
    })
}

/// One running gate attempt or batch, as far as a landing concerns it.
#[derive(Debug)]
struct GateWork {
    /// The main it is built on; `None` before its merge, when it takes the main of that moment.
    base: Option<String>,
    worker: Option<String>,
}

/// Whether main may move now, for documents that waited `waited` ms.
fn may_land(work: &[GateWork], main: &str, waited: i64) -> bool {
    waited >= LAND_BY_MS || work.iter().all(|w| w.base.as_deref() != Some(main))
}

/// A task of a group.
#[derive(Clone, Debug)]
struct Member {
    id: String,
    branch: String,
    /// The commit that was looked through.
    head: String,
}

/// Research branches merged one onto the other, and checked.
#[derive(Debug)]
struct Group {
    members: Vec<Member>,
    /// The main they were merged onto.
    base: String,
    /// The last merge, and the branch it is pushed as.
    commit: String,
    branch: String,
    worker: String,
    /// The folder on the worker it was merged and checked in.
    dir: String,
    /// When its first task began to wait.
    since: i64,
}

/// A check that failed: what it says of the group, the check, and its output.
struct Red<'c> {
    why: String,
    check: &'c Check,
    output: String,
}

#[derive(Debug, thiserror::Error)]
enum LandError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error("{0}")]
    Worker(String),
}

/// What a merge on the worker answered.
enum Merged {
    /// `commit` is the base when that had the branch already.
    Commit {
        base: String,
        head: String,
        commit: String,
    },
    Conflicts(String),
}

/// Lands what waits; one runs beside the dispatcher.
pub(super) struct Lander {
    ctx: RunCtx,
    link: Arc<dyn WorkerLink>,
    /// The gate's landing lock.
    control: Arc<GateControl>,
    /// The group whose check passed, until it lands.
    checked: Option<Group>,
    /// Tasks whose check failed together: one of them at least is at fault.
    suspects: Vec<String>,
    /// The main that fails a check of the project's by itself, and since when that is known.
    red_main: Option<(String, i64)>,
}

impl Lander {
    pub(super) fn new(ctx: RunCtx, link: Arc<dyn WorkerLink>, control: Arc<GateControl>) -> Self {
        Self { ctx, link, control, checked: None, suspects: Vec::new(), red_main: None }
    }

    /// Runs until the run's shutdown.
    pub(super) async fn run(mut self) {
        let shutdown = self.ctx.shutdown.clone();
        let mut events = self.ctx.events.subscribe();
        let mut sweep = tokio::time::interval(SWEEP);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = sweep.tick() => {}
                event = events.recv() => match event {
                    Ok(RunEvent::Gate) | Err(RecvError::Lagged(_)) => {}
                    Ok(_) => continue,
                    Err(RecvError::Closed) => return,
                },
            }
            if let Err(e) = self.pass(now_ms()).await {
                tracing::warn!(error = %e, "could not land the research that waits");
            }
        }
    }

    /// Checks a group if none is checked and it is time, and lands the checked one if it may.
    async fn pass(&mut self, now: i64) -> Result<(), LandError> {
        let ctx = &self.ctx;
        let waiting = ctx.store.research_waiting(ctx.run_id).await?;
        let waits = |m: &Member| waiting.iter().any(|(id, _)| *id == m.id);
        // A task that was taken back or replaced must not land with the others.
        if let Some(group) = self.checked.take_if(|g| !g.members.iter().all(waits)) {
            self.clean(&group.worker, &group.dir).await;
        }
        let Some((_, since)) = waiting.first() else { return Ok(()) };
        if run_paused(ctx).await {
            return Ok(());
        }
        let waited = now.saturating_sub(*since);
        if self.checked.is_none()
            && (waited >= GROUP_WAIT_MS || self.gate_work().await?.is_empty())
            && !self.main_is_red(now).await?
        {
            match self.check(&waiting).await {
                Ok(group) => self.checked = group,
                Err(e) if waited >= GIVE_UP_MS => {
                    for (id, _) in &waiting {
                        self.to_gate(id, &format!("no worker could check it for an hour: {e}")).await?;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let Some(group) = self.checked.take() else { return Ok(()) };
        let landed = self.land(&group).await;
        if matches!(landed, Ok(false)) {
            self.checked = Some(group);
        } else {
            self.clean(&group.worker, &group.dir).await;
        }
        landed.map(drop)
    }

    /// Whether main may move now from `main` on, for documents that waited `waited` ms.
    async fn main_is_free(&self, main: &str, waited: i64) -> Result<bool, StoreError> {
        Ok(pooled(&self.ctx).await || may_land(&self.gate_work().await?, main, waited))
    }

    /// Whether main still fails a check without any of the documents.
    async fn main_is_red(&mut self, now: i64) -> Result<bool, LandError> {
        let Some((red, since)) = &self.red_main else { return Ok(false) };
        let main = self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await?;
        let still = main.as_deref() == Some(red) && now.saturating_sub(*since) < RED_MAIN_MS;
        if !still {
            self.red_main = None;
        }
        Ok(still)
    }

    async fn gate_work(&self) -> Result<Vec<GateWork>, StoreError> {
        let ctx = &self.ctx;
        let attempts = ctx.store.active_gate_attempts(ctx.run_id).await?;
        let batches = ctx.store.active_gate_batches(ctx.run_id).await?;
        let attempts = attempts.into_iter().map(|a| GateWork { base: a.base_sha, worker: a.worker_id });
        let batches = batches.into_iter().map(|b| GateWork { base: Some(b.base_sha), worker: b.worker_id });
        Ok(attempts.chain(batches).collect())
    }

    /// A fresh folder for a group's merges and checks: a gate checkout, so that it can have a
    /// sandbox and the worker's guarded cleanup.
    fn new_dir(&self) -> String {
        format!("gate-batches/{}/research.{}", self.ctx.settings.project, new_ulid())
    }

    /// Has a folder of the lander's removed from its worker.
    async fn clean(&self, worker: &str, dir: &str) {
        if let Err(e) = settle::enqueue_dir_clean(&self.ctx, worker, dir).await {
            tracing::warn!(worker, dir, error = %e, "could not queue a research checkout for cleanup");
        }
    }

    /// The sandbox the project's checks run in, in the checkout `dir`: the one the gate would give
    /// them. `None` when the run has none, or the worker is too old for it.
    fn sandbox(&self, worker: &str, dir: &str) -> Result<Option<Sandbox>, LandError> {
        let able = || sandboxes(self.link.worker_caps(worker).as_ref());
        let Some(plan) = self.ctx.settings.sandbox.as_ref().filter(|_| able()) else { return Ok(None) };
        plan.gate_sandbox(dir).map_err(|e| LandError::Worker(format!("the checkout {dir} gets no sandbox: {e}")))
    }

    /// A worker for the merges and checks, away from the gate's if there is another.
    async fn worker(&self) -> Result<String, LandError> {
        let busy: Vec<String> = self.gate_work().await?.into_iter().filter_map(|w| w.worker).collect();
        let broken = |w: &String| self.link.worker_caps(w).is_some_and(|c| c.sandbox.gate && !c.sandbox.ready);
        let sandboxed = self.ctx.settings.sandbox.is_some();
        let mut online = self.link.online();
        online.retain(|w| !self.ctx.settings.exclude_workers.contains(w) && !(sandboxed && broken(w)));
        let free = online.iter().find(|w| !busy.contains(w)).or(online.first());
        free.cloned().ok_or_else(|| LandError::Worker("no worker is online".into()))
    }

    async fn merge(
        &self,
        (worker, dir): (&str, &str),
        branch: &str,
        into: &str,
        step: &str,
        title: &str,
    ) -> Result<Merged, LandError> {
        let project = &self.ctx.settings.project;
        let input = repo::merge_input(project, dir, branch, into, step, title);
        let secs = u32::try_from(REPO_TIMEOUT.as_secs()).unwrap_or(u32::MAX);
        let lander = self.ctx.names.lander();
        let exec = repo::repo_exec(format!("{lander}.{}", new_ulid()), worker, input, secs, &lander);
        let out = match repo::run(self.link.as_ref(), exec, None, &self.ctx.shutdown).await {
            Ok(out) => out,
            // The branch is at fault (it is gone, say), not the worker: the gate deals with it.
            Err(e @ RepoRunError::Output { .. }) if !e.is_worker_fault() => {
                return Ok(Merged::Conflicts(first_line(&e.to_string())));
            }
            Err(e) => return Err(LandError::Worker(first_line(&e.to_string()))),
        };
        let answer = repo::repo_answer("merge", &out).map_err(LandError::Worker)?;
        let conflicts = repo::sync_conflicts(&out.content);
        if !conflicts.is_empty() {
            return Ok(Merged::Conflicts(format!("it conflicts with main in {}", conflicts.join(", "))));
        }
        let field = |key: &str| {
            let value = answer.get(key).and_then(Value::as_str).filter(|v| crate::git::full_sha(v));
            value.map(str::to_owned).ok_or_else(|| LandError::Worker(format!("repo merge answered without `{key}`")))
        };
        Ok(Merged::Commit { base: field("base")?, head: field("head")?, commit: field("commit")? })
    }

    /// Merges the branches of the longest waiting tasks and runs the project's checks on the
    /// result. Tasks that do not fit go to the gate; `None` when none is left.
    async fn check(&mut self, waiting: &[(String, i64)]) -> Result<Option<Group>, LandError> {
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

    /// Moves main to the group's documents and closes its tasks, if main may move now. Returns
    /// whether the group is done with.
    async fn land(&self, group: &Group) -> Result<bool, LandError> {
        let ctx = &self.ctx;
        let project = &ctx.settings.project;
        let waited = now_ms().saturating_sub(group.since);
        let main = ctx.repos.rev(project, MAIN).await?.unwrap_or_default();
        if group.commit != group.base && !self.main_is_free(&main, waited).await? {
            return Ok(false);
        }
        let mut commit = group.commit.clone();
        if group.commit != group.base {
            let mut base = group.base.clone();
            if main != base {
                let here = self.link.online().contains(&group.worker);
                let worker = if here { group.worker.clone() } else { self.worker().await? };
                let dir = if here { group.dir.clone() } else { self.new_dir() };
                let step = format!("{BRANCHES}{}", new_ulid());
                let title = format!("Merge the documents of {} research task(s)", group.members.len());
                let merged = self.merge((&worker, &dir), &group.branch, MAIN, &step, &title).await;
                if !here {
                    self.clean(&worker, &dir).await;
                }
                match merged? {
                    Merged::Commit { base: b, commit: c, .. } => (base, commit) = (b, c),
                    Merged::Conflicts(why) => {
                        // The next check merges them one by one onto the new main.
                        tracing::info!(%why, "checked research does not fit the new main; checking it again");
                        return Ok(true);
                    }
                }
            }
            // The worker made the merge: what it changes is for the controller to see.
            let changed = ctx.repos.changed_files(project, &base, &commit).await?;
            if commit != base && !documents_only(&changed) {
                return Err(LandError::Worker(format!("the merge {} changes other files", short_commit(&commit))));
            }
            // The gate may have built something on main meanwhile, or the owner paused the run.
            if !self.main_is_free(&base, waited).await? || !land_if_main_at(ctx, &self.control, &commit, &base).await? {
                return Ok(false);
            }
        }
        self.close(group, &commit).await?;
        Ok(true)
    }

    /// The books of a landed group.
    async fn close(&self, group: &Group, commit: &str) -> Result<(), LandError> {
        let ctx = &self.ctx;
        let project = &ctx.settings.project;
        for m in &group.members {
            let Some(ready) = ctx.store.research_landed(ctx.run_id, &m.id, commit).await? else { continue };
            tracing::info!(task = %m.id, %commit, "research documents landed on main");
            self.event(&m.id, Level::Info, "its documents are on main", &format!("Landed at {commit}.")).await;
            for id in std::iter::once(m.id.clone()).chain(ready) {
                ctx.emit(RunEvent::Task { id });
            }
            if let Err(e) = ctx.repos.delete_branch(project, &m.branch).await {
                tracing::warn!(branch = %m.branch, error = %e, "could not delete a landed research branch");
            }
        }
        if let Err(e) = ctx.repos.delete_branches(project, BRANCHES).await {
            tracing::warn!(error = %e, "could not delete the branches of a research landing");
        }
        ctx.emit(RunEvent::Gate);
        Ok(())
    }

    /// Sends a waiting task through the merge gate, with why it does not land here.
    async fn to_gate(&self, id: &str, why: &str) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        ctx.store.gate_enter(ctx.run_id, id).await?;
        self.event(id, Level::Info, "its documents go through the merge gate", why).await;
        ctx.emit(RunEvent::Task { id: id.to_owned() });
        ctx.emit(RunEvent::Gate);
        Ok(())
    }

    async fn event(&self, id: &str, level: Level, what: &str, detail: &str) {
        let event = NewEvent {
            level,
            kind: "gate",
            subject: id.to_owned(),
            title: format!("{id}: {what}"),
            detail: detail.to_owned(),
            link: "tasks",
        };
        if let Err(e) = self.ctx.store.add_event(event).await {
            tracing::warn!(task = %id, error = %e, "could not record a research landing");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::host::LinkError;
    use crate::run::plan::testkit::Kit;
    use crate::run::tools::testgit::TestGit;
    use crate::run::{Check, RunSettings};
    use andaime_core::ToolOutput;
    use andaime_proto::{Capabilities, SandboxCaps};
    use andaime_store::{NewGateBatchEntry, NewTask, TaskData, TaskState};
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use serde_json::json;
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    /// A worker that merges for real and whose checks exit as told.
    struct MergingWorker {
        git: TestGit,
        exit_code: i64,
        /// A file that fails the check wherever it is, and whether the output names it.
        bad: Mutex<Option<(&'static str, bool)>>,
        /// What the check's environment is missing, as the worker says it.
        no_tools: Mutex<Option<&'static str>>,
        /// The commit each check ran on, in the order they ran.
        checked: Mutex<Vec<String>>,
        /// The folders made, by merges and checkouts, and those a sandboxed check ran in.
        dirs: Mutex<[Vec<String>; 2]>,
        merges: Mutex<usize>,
    }

    #[async_trait]
    impl WorkerLink for MergingWorker {
        fn online(&self) -> Vec<String> {
            vec!["w-1".into()]
        }

        fn worker_caps(&self, _worker: &str) -> Option<Capabilities> {
            let sandbox = SandboxCaps { ready: true, gate: true, ..SandboxCaps::default() };
            Some(Capabilities { sandbox, ..Capabilities::default() })
        }

        async fn run(
            &self,
            exec: NewExec,
            sandbox: Option<Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            if exec.tool == "shell" {
                let dir = sandbox.expect("the project's checks run in the checkout's sandbox").dir;
                assert_eq!(exec.cwd.as_ref(), Some(&dir));
                self.dirs.lock().unwrap()[1].push(dir);
                if let Some(why) = *self.no_tools.lock().unwrap() {
                    let metadata = json!({"environment": why});
                    return Ok(ToolOutput { metadata, ..ToolOutput::error("node could not be installed") });
                }
                let head = self.git.git(&["rev-parse", "HEAD"]);
                let bad = self.bad.lock().unwrap().filter(|(file, _)| self.git.files(&head).iter().any(|f| f == file));
                let said = bad.filter(|(_, named)| *named).map_or("ran", |(file, _)| file);
                let code = if bad.is_some() { 1 } else { self.exit_code };
                self.checked.lock().unwrap().push(head);
                return Ok(ToolOutput { metadata: json!({"exit_code": code}), ..ToolOutput::ok(said) });
            }
            assert!(sandbox.is_none(), "the repo tool works on a checkout from outside");
            let part = |key: &str| exec.input[key].as_str().unwrap().to_owned();
            self.dirs.lock().unwrap()[0].push(part("dir"));
            if part("action") == "checkout_commit" {
                self.git.git(&["checkout", "--quiet", "--force", "--detach", &part("commit")]);
                return Ok(ToolOutput::ok("{}"));
            }
            *self.merges.lock().unwrap() += 1;
            let merged = self.git.merge(&part("branch"), &part("into"), &part("gate_branch"));
            let answer = match merged {
                Ok([base, head, commit]) => json!({
                    "merged": true, "no_op": base == commit, "base": base, "head": head, "commit": commit, "conflicts": [],
                }),
                Err(files) => json!({"merged": false, "conflicts": files}),
            };
            Ok(ToolOutput::ok(answer.to_string()))
        }

        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    struct World {
        kit: Kit,
        worker: Arc<MergingWorker>,
        lander: Lander,
    }

    impl World {
        async fn new(exit_code: i64) -> Self {
            let kit = Kit::new().await;
            let git = TestGit::new(&kit).await;
            let worker = Arc::new(MergingWorker {
                git,
                exit_code,
                bad: Mutex::default(),
                no_tools: Mutex::default(),
                checked: Mutex::default(),
                dirs: Mutex::default(),
                merges: Mutex::default(),
            });
            let check = Check { name: "ci".into(), command: "sh ./ci.sh".into(), timeout_secs: 60, ..Check::default() };
            let sandbox = Some(crate::sandbox::SandboxPlan {
                image: crate::sandbox::DEFAULT_IMAGE.into(),
                cpus: 2.0,
                memory_mb: 4096,
                pids: 512,
                profiles: crate::sandbox::NetProfile::built_in(),
                gate: crate::sandbox::GateSandbox::default(),
            });
            let settings = RunSettings { checks: vec![check], sandbox, ..(*kit.ctx.settings).clone() };
            let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
            let lander = Lander::new(ctx, Arc::clone(&worker) as Arc<dyn WorkerLink>, Arc::default());
            Self { kit, worker, lander }
        }

        /// A research task that ended with `file` on its branch, cut from main now.
        async fn ended(&self, n: usize, file: &str, content: &str) -> String {
            let store = &self.kit.ctx.store;
            let run = self.kit.ctx.run_id;
            let agent = format!("builder-0{n}");
            self.kit.add_agent(&agent).await;
            let data = TaskData { files: vec![file.into()], ..TaskData::default() };
            let task = NewTask {
                key: "k".into(),
                cluster: "core".into(),
                title: format!("Question {n}"),
                kind: "research".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: data.clone(),
            };
            let id = store.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0);
            assert!(store.dispatch_task(&id, &agent, "w-1", data).await.unwrap());
            let main = self.main();
            let head = self.worker.git.commit_on(&main, &format!("task/{id}"), file, content);
            store.hold_research(run, &id, &agent, &json!({ COMMIT: head }), &[file.to_owned()]).await.unwrap();
            id
        }

        /// A task that passed the gate's checks on main and waits to land, and that main.
        async fn passed_the_gate(&self) -> (NewGateBatchEntry, String) {
            let (store, run, main) = (&self.kit.ctx.store, self.kit.ctx.run_id, self.main());
            let task = NewTask {
                key: "g".into(),
                cluster: "core".into(),
                title: "In the gate".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData::default(),
            };
            let task_id = store.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0);
            assert!(store.claim_task(&task_id, "builder-09", TaskData::default()).await.unwrap());
            let gate_id = store.gate_enter(run, &task_id).await.unwrap();
            let carry = andaime_store::AttemptCarry::default();
            let claimed =
                store.claim_gate_attempt(gate_id, 0, 0, "w-1", "gate-attempts/p/1", "gate/x", "fp", "", carry);
            let attempt_id = claimed.await.unwrap().unwrap().id;
            assert!(store.attempt_record_candidate(attempt_id, &main, "head", "merged", "tree").await.unwrap());
            let timings = andaime_store::AttemptTimings::default();
            assert!(store.attempt_ready(attempt_id, &[], None, None, None, &timings).await.unwrap());
            (NewGateBatchEntry { gate_id, attempt_id, task_id, rank: 0 }, main)
        }

        fn main(&self) -> String {
            self.worker.git.rev("main").unwrap()
        }

        /// How many checks ran on main itself, and how many on documents.
        fn checks(&self, main: &str) -> (usize, usize) {
            let checked = self.worker.checked.lock().unwrap();
            let on_main = checked.iter().filter(|c| *c == main).count();
            (on_main, checked.len() - on_main)
        }

        /// The folders that wait to be removed from the worker.
        async fn to_clean(&self) -> Vec<String> {
            let queues = settle::all_cleanup_queues(&self.kit.ctx).await.unwrap();
            queues.into_iter().flat_map(|(_, queue)| queue).map(|item| item.dir).collect()
        }

        async fn state(&self, id: &str) -> TaskState {
            self.kit.ctx.store.task(id).await.unwrap().unwrap().state
        }

        async fn queued(&self) -> Vec<String> {
            let rows = self.kit.ctx.store.gate_rows(self.kit.ctx.run_id, 10).await.unwrap();
            let mut ids: Vec<String> = rows.into_iter().map(|r| r.task_id).collect();
            ids.sort();
            ids
        }
    }

    #[tokio::test]
    async fn research_lands_together_after_one_check_and_without_the_gate() {
        let mut w = World::new(0).await;
        let a = w.ended(1, "docs/a.md", "# A\n").await;
        let b = w.ended(2, "docs/b.md", "# B\n").await;
        w.lander.pass(now_ms()).await.unwrap();

        let main = w.main();
        assert_eq!(w.worker.git.files(&main), ["docs/a.md", "docs/b.md", "src/a.rs"]);
        assert_eq!(*w.worker.checked.lock().unwrap(), std::slice::from_ref(&main), "one check, on what landed");
        for id in [&a, &b] {
            let row = w.kit.ctx.store.task(id).await.unwrap().unwrap();
            assert_eq!(row.state, TaskState::Merged);
            assert_eq!(row.data.result.unwrap()["landed"].as_str(), Some(main.as_str()));
            assert!(w.worker.git.rev(&format!("task/{id}")).is_none(), "its branch is gone");
        }
        assert!(w.queued().await.is_empty());
        assert!(w.kit.ctx.repos.branches("demo", BRANCHES).await.unwrap().is_empty());
        let dirs = w.worker.dirs.lock().unwrap().clone();
        assert_eq!((dirs[0][0].as_str(), dirs[0].len()), (dirs[1][0].as_str(), 2), "merged and checked in one folder");
        assert_eq!(w.to_clean().await, dirs[1], "which goes when they landed");
    }

    #[tokio::test]
    async fn documents_that_turn_the_projects_check_red_stay_off_main() {
        let mut w = World::new(0).await;
        *w.worker.bad.lock().unwrap() = Some(("docs/a.md", false));
        let a = w.ended(1, "docs/a.md", "# A\n").await;
        let main = w.main();
        w.lander.pass(now_ms()).await.unwrap();
        assert_eq!((w.main(), w.queued().await, w.state(&a).await), (main.clone(), vec![a], TaskState::Gate));
        assert_eq!(w.checks(&main), (1, 1), "main passes without it, so it is at fault");
        // It is the gate's now.
        w.lander.pass(now_ms()).await.unwrap();
        assert_eq!(w.checks(&main), (1, 1));
    }

    /// Every task used to be sent to the gate one by one when main itself failed the check.
    #[tokio::test]
    async fn research_waits_while_main_fails_the_check_by_itself() {
        let mut w = World::new(0).await;
        *w.worker.bad.lock().unwrap() = Some(("src/a.rs", false));
        let ids = [w.ended(1, "docs/a.md", "# A\n").await, w.ended(2, "docs/b.md", "# B\n").await];
        let red = w.main();
        w.lander.pass(now_ms()).await.unwrap();
        w.lander.pass(now_ms()).await.unwrap();
        assert_eq!((w.checks(&red), w.queued().await.len()), ((1, 1), 0), "nothing is tried again on the same main");
        let dirs = w.worker.dirs.lock().unwrap()[1].clone();
        assert_eq!(w.to_clean().await.len(), 2);
        assert!(w.to_clean().await.iter().all(|d| dirs.contains(d)), "neither checkout stays behind");
        w.lander.pass(now_ms() + RED_MAIN_MS).await.unwrap();
        assert_eq!(w.checks(&red), (2, 2), "it may have been a passing trouble");

        // Main moves on, and passes.
        *w.worker.bad.lock().unwrap() = None;
        w.worker.git.land("src/b.rs", "y = 2\n").await;
        w.lander.pass(now_ms()).await.unwrap();
        for id in &ids {
            assert_eq!(w.state(id).await, TaskState::Merged);
        }
    }

    #[tokio::test]
    async fn a_worker_without_the_declared_tools_is_not_the_documents_fault() {
        let mut w = World::new(0).await;
        *w.worker.no_tools.lock().unwrap() = Some("unavailable");
        let a = w.ended(1, "docs/a.md", "# A\n").await;
        let e = w.lander.pass(now_ms()).await.unwrap_err();
        assert!(matches!(&e, LandError::Worker(why) if why.contains("declared tools")), "{e}");
        assert_eq!((w.queued().await.len(), w.to_clean().await.len()), (0, 1), "it waits, and its folder goes");
        w.lander.pass(now_ms() + GIVE_UP_MS).await.unwrap();
        assert_eq!(w.queued().await, [a], "but not for ever");
    }

    /// One bad document among many used to send all of them through the gate, one by one. Lands four
    /// with the third at fault, and returns how many checks that took.
    async fn checks_until_all_but_the_bad_one_landed(named: bool) -> usize {
        const FILES: [&str; 4] = ["docs/1.md", "docs/2.md", "docs/3.md", "docs/4.md"];
        let mut w = World::new(0).await;
        *w.worker.bad.lock().unwrap() = Some((FILES[2], named));
        let mut ids = Vec::new();
        for (n, file) in FILES.iter().enumerate() {
            ids.push(w.ended(n + 1, file, "# A question\n").await);
        }
        while !w.kit.ctx.store.research_waiting(w.kit.ctx.run_id).await.unwrap().is_empty() {
            w.lander.pass(now_ms()).await.unwrap();
        }
        assert_eq!(w.queued().await, [ids[2].clone()]);
        assert_eq!(w.worker.git.files(&w.main()), ["docs/1.md", "docs/2.md", "docs/4.md", "src/a.rs"]);
        assert!(w.lander.suspects.is_empty());
        w.worker.checked.lock().unwrap().len()
    }

    #[tokio::test]
    async fn a_document_the_failed_check_names_goes_to_the_gate_and_the_rest_lands() {
        assert_eq!(checks_until_all_but_the_bad_one_landed(true).await, 2, "all four, then without it");
    }

    #[tokio::test]
    async fn a_bad_document_nobody_names_is_found_by_halving() {
        assert_eq!(
            checks_until_all_but_the_bad_one_landed(false).await,
            5,
            "all, main, the first two, the third, the last"
        );
    }

    #[tokio::test]
    async fn checked_documents_go_onto_a_newer_main_with_one_merge() {
        let mut w = World::new(0).await;
        let a = w.ended(1, "docs/a.md", "# A\n").await;
        let b = w.ended(2, "docs/b.md", "# B\n").await;
        let waiting = w.kit.ctx.store.research_waiting(w.kit.ctx.run_id).await.unwrap();
        w.lander.checked = w.lander.check(&waiting).await.unwrap();
        let landed = w.worker.git.land("src/b.rs", "y = 2\n").await;
        *w.worker.merges.lock().unwrap() = 0;
        w.lander.pass(now_ms()).await.unwrap();
        let main = w.main();
        assert_eq!(w.worker.git.files(&main), ["docs/a.md", "docs/b.md", "src/a.rs", "src/b.rs"]);
        assert_eq!(w.worker.git.git(&["rev-parse", &format!("{main}^1")]), landed);
        assert_eq!((*w.worker.merges.lock().unwrap(), w.worker.checked.lock().unwrap().len()), (1, 1));
        assert_eq!((w.state(&a).await, w.state(&b).await), (TaskState::Merged, TaskState::Merged));
    }

    #[tokio::test]
    async fn a_conflict_or_a_changed_branch_goes_to_the_gate_and_the_rest_lands() {
        let mut w = World::new(0).await;
        let a = w.ended(1, "docs/a.md", "# A\n").await;
        let b = w.ended(2, "docs/b.md", "# B\n").await;
        let c = w.ended(3, "docs/c.md", "# C\n").await;
        w.worker.git.land("docs/a.md", "# Another A\n").await;
        // Something pushed to the branch after `finish` looked through it.
        let head = w.worker.git.rev(&format!("task/{b}")).unwrap();
        w.worker.git.commit_on(&head, &format!("task/{b}"), "src/a.rs", "x = 2\n");
        w.lander.pass(now_ms()).await.unwrap();
        w.lander.pass(now_ms()).await.unwrap();
        assert_eq!(w.queued().await, [a, b]);
        assert_eq!(w.state(&c).await, TaskState::Merged);
        assert_eq!(w.worker.git.files(&w.main()), ["docs/a.md", "docs/c.md", "src/a.rs"]);
        assert_eq!(w.worker.git.git(&["show", "main:src/a.rs"]), "x = 1");
    }

    /// Where what passed the gate stays passed, neither attempts nor the batches that are checked mind
    /// that main moves: documents wait for nobody.
    #[tokio::test]
    async fn beside_work_that_stays_passed_research_lands_at_once() {
        let mut w = World::new(0).await;
        let settings = RunSettings { gate_batch_size: 4, ..(*w.lander.ctx.settings).clone() };
        w.lander.ctx.settings = Arc::new(settings);
        let (store, run) = (w.kit.ctx.store.clone(), w.kit.ctx.run_id);
        let (member, base) = w.passed_the_gate().await;
        let members = [member];
        let a = w.ended(1, "docs/a.md", "# A\n").await;
        let batch = store.create_gate_batch(run, &base, "fp", "w-1", "gate-batches/p/", "x", &members);
        let batch = batch.await.unwrap().unwrap();

        w.lander.pass(now_ms() + GROUP_WAIT_MS).await.unwrap();
        assert_eq!((w.state(&a).await, w.checks(&base)), (TaskState::Merged, (0, 1)));
        assert_ne!(w.main(), base);
        let batch = store.gate_batch(batch.id).await.unwrap().unwrap();
        assert!(batch.state.is_active(), "what is checked goes on");
    }

    #[tokio::test]
    async fn a_landing_cut_short_before_its_books_is_finished_later() {
        let mut w = World::new(0).await;
        let a = w.ended(1, "docs/a.md", "# A\n").await;
        let [_, _, commit] = w.worker.git.merge(&format!("task/{a}"), "main", "gate/research.x").unwrap();
        w.worker.git.move_main(&commit).await;
        w.lander.pass(now_ms()).await.unwrap();
        assert_eq!((w.main(), w.state(&a).await), (commit, TaskState::Merged));
        assert!(w.worker.checked.lock().unwrap().is_empty(), "nothing new to check");
    }

    #[tokio::test]
    async fn a_paused_run_lands_nothing() {
        let mut w = World::new(0).await;
        let a = w.ended(1, "docs/a.md", "# A\n").await;
        w.kit.ctx.store.set_run_paused(w.kit.ctx.run_id, true).await.unwrap();
        w.lander.pass(now_ms()).await.unwrap();
        assert_eq!((w.state(&a).await, *w.worker.merges.lock().unwrap()), (TaskState::Gate, 0));
    }

    /// The pause and the move of main take the same lock, so nothing lands once a pause is written.
    #[tokio::test]
    async fn a_pause_written_during_the_check_stops_the_landing() {
        let mut w = World::new(0).await;
        let a = w.ended(1, "docs/a.md", "# A\n").await;
        let main = w.main();
        let (control, worker) = (Arc::clone(&w.lander.control), Arc::clone(&w.worker));
        let (store, run) = (w.kit.ctx.store.clone(), w.kit.ctx.run_id);
        let guard = control.lock().await;
        let pause = async {
            while worker.checked.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            store.set_run_paused(run, true).await.unwrap();
            drop(guard);
        };
        let (landed, ()) = tokio::join!(w.lander.pass(now_ms()), pause);
        landed.unwrap();
        assert_eq!((w.main(), w.state(&a).await), (main, TaskState::Gate));

        store.set_run_paused(run, false).await.unwrap();
        w.lander.pass(now_ms()).await.unwrap();
        assert_eq!(w.state(&a).await, TaskState::Merged);
        assert_eq!(w.worker.checked.lock().unwrap().len(), 1, "it was checked already");
        assert!(control.is_direct(&w.main()), "an attempt that loses main to it loses to its own run");
    }

    #[test]
    fn main_moves_only_when_no_gate_attempt_is_built_on_it() {
        let on = |base: Option<&str>| GateWork { base: base.map(str::to_owned), worker: None };
        assert!(may_land(&[], "m2", 0), "the gate is quiet");
        assert!(may_land(&[on(Some("m1")), on(None)], "m2", 0), "one is stale already, one takes the new main");
        assert!(!may_land(&[on(Some("m1")), on(Some("m2"))], "m2", LAND_BY_MS - 1), "its CI would be lost");
        assert!(may_land(&[on(Some("m2"))], "m2", LAND_BY_MS), "but documents do not wait for ever");
    }

    #[test]
    fn only_documents_under_docs_land_without_the_gate() {
        let only = |files: &[&str]| documents_only(&files.iter().map(|f| (*f).to_owned()).collect::<Vec<_>>());
        assert!(only(&["docs/a.md", "docs/research/limits.csv"]));
        for bad in ["README.md", "docs/run.sh", "docs", "docs/a", "src/docs/a.md", "docs/../a.md", "docs/.git/a.md"] {
            assert!(!only(&["docs/a.md", bad]), "{bad}");
        }
        assert!(!only(&[]));
    }

    #[test]
    fn links_programs_large_files_and_keys_are_found() {
        let look = |head: &str, added: &str| {
            let patch = format!(
                "diff --git a/docs/a.md b/docs/a.md\n{head}\n--- a/docs/a.md\n+++ b/docs/a.md\n@@ -7,2 +7,3 @@ x\n same\n-old\n+new\n+{added}\n"
            );
            inspect(&json!({"patch": patch, "truncated": false}))
        };
        assert_eq!(look("new file mode 100644", "Use a token such as sk-your-key-goes-here-please."), Finding::Plain);
        for mode in ["new file mode 120000", "new file mode 160000", "old mode 100644\nnew mode 100755"] {
            assert!(matches!(look(mode, "x"), Finding::Unfit(_)), "{mode}");
        }
        for key in ["key: AKIA0123456789ABCDEF", "`sk-abcdefghij0123456789`", "-----BEGIN OPENSSH PRIVATE KEY-----"] {
            assert_eq!(look("index 1..2 100644", key), Finding::Secret("docs/a.md line 9".into()), "{key}");
        }
        let binary = json!({"patch": "diff --git a/docs/a.txt b/docs/a.txt\nBinary files a/docs/a.txt and b/docs/a.txt differ\n", "truncated": false});
        assert!(matches!(inspect(&binary), Finding::Unfit(_)));
        assert!(matches!(inspect(&json!({"patch": "", "truncated": true})), Finding::Unfit(_)));
        assert!(matches!(inspect(&json!({})), Finding::Unfit(_)));
    }
}
