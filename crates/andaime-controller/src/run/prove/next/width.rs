//! How much is worked on at once, and who has room for it.

use crate::run::dispatch::priority_of;
use crate::run::prove::wave::{self, Ground};
use crate::run::{Cluster, RunCtx};
use andaime_agent::{Priority, Role};
use andaime_store::{StoreError, TaskRow, TaskState};

/// So many outcomes are worked on at once in a team that is no larger.
const AT_ONCE: usize = 24;
/// At least so many where a plan was built side by side and no outcome works as a whole yet.
const AT_FIRST: usize = 8;
/// One of so many agents may be at a test ([`Width::tests`]).
const TESTS_OF: usize = 4;
/// A piece of work that was sent back so often is one of those that show that too much is built at once, and
/// so many pieces have to be on their way before they show anything.
const SENT_BACK: u32 = 2;
const SHOWS: usize = 4;

/// So many outcomes are worked on at once when `works` of them worked. The first is built alone: it
/// is what all the others stand on. Once it worked, only what an outcome needs holds it up.
pub(in crate::run::prove) fn at_once(works: usize) -> usize {
    if works == 0 { 1 } else { AT_ONCE }
}

/// How much is done at the same time in a project: with a plan it follows the size of the team, what is on
/// main and how much of it is sent back; without one the first outcome is built alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::run::prove) struct Width {
    /// The plan is there: it says what each outcome gives the others.
    pub planned: bool,
    pub ground: Ground,
    pub team: usize,
    /// Half of what is on its way was sent back again and again.
    pub crowded: bool,
}

impl Width {
    pub(in crate::run::prove) async fn of(ctx: &RunCtx) -> Result<Self, StoreError> {
        let mut open = ctx.store.open_tasks(ctx.run_id).await?;
        open.retain(TaskRow::own_piece);
        let back = open.iter().filter(|t| t.data.send_backs >= SENT_BACK).count();
        let slices = wave::ground(ctx).await?;
        Ok(Self {
            planned: slices.planned,
            ground: slices.ground,
            team: team(ctx),
            crowded: open.len() >= SHOWS && back * 2 >= open.len(),
        })
    }

    /// So many outcomes are worked on at once when `works` of them worked.
    pub(in crate::run::prove) fn outcomes(self, works: usize) -> usize {
        let most = match (self.ground, works) {
            (Ground::Slice, _) => return 0,
            (Ground::Unplanned, 0) => return at_once(0),
            (Ground::There, 0) => (self.team / 2).max(AT_FIRST),
            (_, works) => self.team.max(at_once(works)),
        };
        if self.crowded && self.ground == Ground::There { most.div_ceil(2) } else { most }
    }

    /// So many tests are written at once, `least` in a small team. All agents share the turns the models
    /// have: with everybody at a test each took three times as long, and those who built waited with them.
    /// A few at a time bring the first tests soon, and always more of them than goals get done.
    pub(in crate::run::prove) fn tests(self, least: usize) -> usize {
        least.max(self.team / TESTS_OF)
    }

    /// Whether builders with nothing else to do begin on outcomes whose needs do not work yet.
    pub(in crate::run::prove) fn in_advance(self) -> bool {
        self.ground == Ground::There
    }
}

/// The most agents the project may have at work: its clusters, and those the pool may add to them.
pub(super) fn team(ctx: &RunCtx) -> usize {
    let settings = &ctx.settings;
    let extra = if settings.pool.autoscale { settings.pool.max_extra } else { 0 };
    let all = settings.clusters.iter().map(|c| c.agents).fold(extra, u32::saturating_add);
    usize::try_from(all).unwrap_or(usize::MAX)
}

/// Whether an open task has an agent, or gets the next one that is free. One whose work waits for the merge
/// gate is free for another, and so is one that only an improvement waits for.
fn takes(task: &TaskRow) -> bool {
    match task.state {
        TaskState::Gate | TaskState::Paused => false,
        TaskState::Ready | TaskState::Waiting => priority_of(&task.priority) != Priority::Improve,
        _ => true,
    }
}

/// How many agents of the clusters with `role` have nothing to do, for each cluster. `open`: the run's
/// open tasks.
pub(in crate::run::prove) fn free_seats(ctx: &RunCtx, open: &[TaskRow], role: Role) -> Vec<(String, usize)> {
    let of = |c: &Cluster| {
        let taken = open.iter().filter(|t| takes(t) && t.cluster == c.id).count();
        (c.id.clone(), usize::try_from(c.agents).unwrap_or(0).saturating_sub(taken))
    };
    ctx.settings.clusters.iter().filter(|c| c.role == role).map(of).collect()
}

/// So many more pieces of work find a builder: one that has nothing to do, or one that the pool adds. It
/// adds none before work waits for it, so whoever counts only those that are there keeps the team small.
pub(in crate::run::prove) fn builders_to_have(ctx: &RunCtx, open: &[TaskRow]) -> usize {
    let free = free_seats(ctx, open, Role::Builder).into_iter().map(|(_, seats)| seats).sum();
    let grows = ctx.settings.pool.autoscale && !builders_of(ctx).is_empty();
    if grows { team(ctx).saturating_sub(open.iter().filter(|t| takes(t)).count()).max(free) } else { free }
}

/// The clusters whose agents build, each with how many it has.
pub(in crate::run::prove) fn builders_of(ctx: &RunCtx) -> Vec<(String, u32)> {
    let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
    ctx.settings.clusters.iter().filter(builds).map(|c| (c.id.clone(), c.agents)).collect()
}

/// The cluster that builds the next piece after `earlier`: the one that built the last, or the
/// largest.
pub(in crate::run::prove) fn builders(ctx: &RunCtx, earlier: &[TaskRow]) -> Option<String> {
    let mut all: Vec<&Cluster> =
        ctx.settings.clusters.iter().filter(|c| c.role == Role::Builder && c.agents > 0).collect();
    all.sort_by_key(|c| std::cmp::Reverse(c.agents));
    let last = earlier.iter().rev().find_map(|t| all.iter().find(|c| c.id == t.cluster));
    last.or(all.first()).map(|c| c.id.clone())
}
