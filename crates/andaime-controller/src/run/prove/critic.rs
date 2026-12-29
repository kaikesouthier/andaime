//! The critic: while builders have nothing to do, what is finished is judged part by part, and each
//! that is not good enough yet becomes a task of its own.
//!
//! An outcome works when its test says so, and nobody asks further. Whether a page looks careless,
//! whether a customer reaches what belongs to another, what happens to the same request sent twice, or
//! whether a break would be noticed, no test of an outcome says. So the auditor takes one part and one
//! question at a time ([`page`], [`part`]) and names what a demanding colleague would send back. The
//! parts have little to do with each other, so they are mended side by side.
//!
//! A page is judged by its pictures. For all else the auditor only reads, so what it names is a claim:
//! the builder shows it first, with a test that fails because of it, and leaves what cannot be shown. Some
//! types of agents use the product instead ([`super::trial`]): what they find, the machine has seen itself.
//!
//! What was found good is left alone, and nothing is judged more often than its rounds allow, until so
//! much of what it was judged by changed that the old verdict says little ([`Judged::outdated_by`]). So
//! it does not end with the first pass through a project that others keep changing, and it never judges
//! the same twice. It asks only while there is room, so no other work waits for it. Only one of the types of
//! agents may always begin ([`Critic::has_place`]).

mod account;
mod again;
mod due;
mod lens;
mod look;
mod memory;
mod of;
mod page;
mod part;
mod places;
mod starts;
mod turn;
mod verdict;

pub(crate) use self::account::accounts;
pub(super) use self::again::{Faults, faults_of};
pub(crate) use self::lens::{is_type, types};
use self::look::Look;
use self::memory::Memory;
use self::places::Place;
use super::trial::{self, Found, Probe, Still};
use super::{Recipe, Standing, standing};
use crate::run::done::is_done;
use crate::run::gate::{GateError, GateExec};
use crate::run::{ModelRole, RunCtx, wait_while_paused};
use andaime_store::{StoreError, TaskRow, TaskState};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::{Id, JoinSet};
use tokio::time::Instant;

/// How often it asks itself whether there is room for more.
const ASKS: Duration = Duration::from_secs(60);
/// How often it asks what was judged so long ago that it has to be judged again.
const AGAIN: Duration = Duration::from_secs(3 * 60);
/// The most pages of a project that are judged, those opened most often first.
const PAGES: usize = 40;
/// So much is judged at once, and so many pages of it: each of those builds the product first.
const AT_ONCE: usize = 8;
const PAGES_AT_ONCE: usize = 4;
/// So many use the product at once, each in a copy of its own for up to an hour.
const TRIALS_AT_ONCE: usize = 2;
/// So many tests of the machine's own are laid beside the product for whoever uses it.
const EXAMPLES: usize = 3;
/// The most faults of one part in one task.
const NAMED: usize = 6;
/// The most files named that changed since the last time.
const SINCE: usize = 30;
/// One judgment gets this long; that of a page builds and shows it too.
const BUDGET: Duration = Duration::from_secs(900);
const PAGE_BUDGET: Duration = Duration::from_secs(1200);
/// How the critic begins when a page did not come up, for it runs without the rest of the product.
const CANNOT_SEE: &str = "cannot see";
/// A task of its own that is paused so long is given up: the next look starts anew.
const PAUSED_MS: i64 = 45 * 60_000;
/// Who made its tasks.
const FOR_LOOKS: &str = andaime_store::FOR_LOOKS;

/// Judges what is finished in a run while there is room, until the run ends.
pub async fn run_critic(ctx: RunCtx, exec: Arc<dyn GateExec>) {
    let mut events = ctx.events.subscribe();
    let mut critic = Critic::new(ctx, exec);
    loop {
        if is_done(&critic.ctx).await || !wait_while_paused(&critic.ctx, &mut events).await {
            return;
        }
        match critic.go().await {
            Ok(()) | Err(GateError::Stopped) => {}
            Err(error) => tracing::warn!(%error, "what is finished could not be judged"),
        }
        tokio::select! {
            () = critic.ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(ASKS) => {}
        }
    }
}

/// What came of one look.
#[derive(Debug, PartialEq, Eq)]
enum Said {
    /// What the critic would send back; nothing for what is good.
    Faults(Vec<String>),
    /// What came of using the product.
    Used(Found),
    /// What became of the faults that were found before.
    Again(Vec<(Probe, Still)>),
    /// The product does not come up where nothing gets out, and why.
    Down(String),
    /// There was no verdict.
    Nothing,
    /// It was cut short by something that has nothing to do with it.
    Later,
}

/// Whether nobody judges what is finished: the owner wants no more than the goals ask, or no model audits.
fn nobody(ctx: &RunCtx) -> bool {
    ctx.settings.critic.nobody || ctx.models.routes(ModelRole::Audit).is_err()
}

/// Whether the critic has nothing more to judge in what works at `main`: until then the project is not
/// done, though all outcomes work. Without a critic nobody is waited for.
///
/// # Errors
/// The store failed.
pub(crate) async fn is_through(ctx: &RunCtx, exec: &Arc<dyn GateExec>, main: &str) -> Result<bool, StoreError> {
    Ok(left(ctx, exec, main).await? == (0, 0))
}

/// How many parts of what works at `main` are judged now, and how many wait for that.
///
/// # Errors
/// The store failed.
pub(crate) async fn left(ctx: &RunCtx, exec: &Arc<dyn GateExec>, main: &str) -> Result<(usize, usize), StoreError> {
    if nobody(ctx) {
        return Ok((0, 0));
    }
    let critic = Critic::new(ctx.clone(), Arc::clone(exec));
    let memory = critic.memory().await?;
    let due = critic.due(&memory, &[], &critic.works().await?, main).await.len();
    Ok((memory.going, due.saturating_sub(memory.going)))
}

/// Whether nothing of `pages`, by their names, is judged or mended any more; without any, nothing at all.
///
/// # Errors
/// The store failed.
pub(crate) async fn is_through_with(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    main: &str,
    pages: &[String],
) -> Result<bool, StoreError> {
    if nobody(ctx) {
        return Ok(true);
    }
    let open = ctx.store.open_tasks(ctx.run_id).await?;
    let mends = |t: &TaskRow| pages.is_empty() || t.title.split(' ').any(|word| pages.iter().any(|p| p == word));
    if open.iter().any(|t| t.data.created_by == FOR_LOOKS && mends(t)) {
        return Ok(false);
    }
    if pages.is_empty() {
        return is_through(ctx, exec, main).await;
    }
    let critic = Critic::new(ctx.clone(), Arc::clone(exec));
    let due = critic.due(&critic.memory().await?, &[], &[], main).await;
    Ok(!due.iter().any(|look| pages.contains(&look.of.name())))
}

fn key(ctx: &RunCtx) -> String {
    format!("critic.{}", ctx.run_id)
}

/// What the critic knows of what it judged so far.
async fn remembered(ctx: &RunCtx) -> Result<Memory, StoreError> {
    let text = ctx.store.meta(&key(ctx)).await?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
}

struct Critic {
    ctx: RunCtx,
    exec: Arc<dyn GateExec>,
    going: JoinSet<Said>,
    /// What is judged now, by the task that does it.
    looks: HashMap<Id, Arc<Look>>,
    /// Main as it was when nothing was left to judge, and how many outcomes worked.
    all_judged: Option<(String, usize)>,
    /// When it last asked what is out of date.
    again: Option<Instant>,
    /// The checkouts of the controller before this one are cleaned.
    clean: bool,
    /// The checkouts that are there now.
    places: Vec<Place>,
}

impl Critic {
    fn new(ctx: RunCtx, exec: Arc<dyn GateExec>) -> Self {
        Self {
            ctx,
            exec,
            going: JoinSet::new(),
            looks: HashMap::new(),
            all_judged: None,
            again: None,
            clean: false,
            places: Vec::new(),
        }
    }

    async fn memory(&self) -> Result<Memory, StoreError> {
        remembered(&self.ctx).await
    }

    async fn keep(&self, memory: &Memory) -> Result<(), StoreError> {
        let text = serde_json::to_string(memory).map_err(|_| StoreError::Encode("what the critic remembers"))?;
        self.ctx.store.set_meta(&key(&self.ctx), &text).await
    }

    async fn works(&self) -> Result<Vec<(String, String)>, StoreError> {
        works(&self.ctx).await
    }
}

/// The outcomes that work, in order: their names and what each says. What the owner said yes to is judged.
async fn works(ctx: &RunCtx) -> Result<Vec<(String, String)>, StoreError> {
    let mut works = super::list(ctx).await?;
    works.retain(|(row, last)| !row.data.is_approval() && standing(row, last.as_ref()) == Standing::Works);
    Ok(works.into_iter().map(|(row, _)| (row.id, row.data.says)).collect())
}

/// Whether nobody gets on with a task that was only suggested: it was handed back, or paused for long.
fn lost(task: &TaskRow, now: i64) -> bool {
    let long = now.saturating_sub(task.updated_at) >= PAUSED_MS;
    task.suggested()
        && task.state == TaskState::Paused
        && (task.data.recovery_escalated || task.data.last_failure.is_some() || long)
}

/// `says` as a numbered list.
fn numbered(says: &[String]) -> String {
    says.iter().zip(1..).fold(String::new(), |mut s, (says, n)| {
        let _ = write!(s, "\n{n}. {}\n", says.trim());
        s
    })
}

#[cfg(test)]
#[path = "critic_tests.rs"]
mod tests;

#[cfg(test)]
mod used_tests;
