//! What waits for a planner and what runs: the requests, which of them share a session, which goes
//! next, and the answer each one gets.
//!
//! A re-plan costs a whole planner session, and the overseer asks for the same thing in new words.
//! So a request joins one that waits for the same cluster or tasks, with its reasons added, and a
//! request a planner already works on is not queued again.

use super::PlanError;
use super::request::{PlanKind, PlanRequest};
use crate::run::RunCtx;
use crate::run::control::quote;
use crate::run::flow::FlowLimits;
use andaime_agent::Ended;
use std::collections::HashMap;
use tokio::sync::oneshot;
use tokio::task::{Id, JoinError, JoinSet};

/// Most tasks one planner session repairs: reissues that wait together share a session.
const MAX_REPAIRS: usize = 5;
/// The longest a waiting request's reasons grow, in characters.
const MAX_REASONS_CHARS: usize = 6_000;
/// A refill that has waited this long goes before every re-plan.
const REFILL_WAITS_MS: i64 = 5 * 60_000;
/// How much of a request's reason the overseer's digest shows, in characters.
const SHOWN_REASON_CHARS: usize = 160;

/// A request to the planner pool, and who waits to hear what became of it.
#[derive(Debug)]
pub struct PlanAsk {
    pub request: PlanRequest,
    answer: Option<oneshot::Sender<Queued>>,
}

impl From<PlanRequest> for PlanAsk {
    fn from(request: PlanRequest) -> Self {
        Self { request, answer: None }
    }
}

impl PlanAsk {
    /// A request whose sender waits for the answer.
    pub(crate) fn answered(request: PlanRequest) -> (Self, oneshot::Receiver<Queued>) {
        let (tx, rx) = oneshot::channel();
        (Self { request, answer: Some(tx) }, rx)
    }

    pub(crate) fn split(self) -> (PlanRequest, Answer) {
        (self.request, Answer(self.answer))
    }
}

/// Where the pool says what became of a request.
pub(crate) struct Answer(Option<oneshot::Sender<Queued>>);

impl Answer {
    pub(crate) fn send(self, queued: Queued) {
        if let Some(tx) = self.0 {
            // The sender may have stopped waiting; what it asked for stands.
            let _ = tx.send(queued);
        }
    }
}

/// What became of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Queued {
    /// It waits for a free planner, behind this many others.
    Waiting { behind: usize },
    /// Its reasons were added to a request that waits already.
    Joined,
    /// Not queued: a planner works on the same now.
    Running,
    /// Not queued: the request it belongs to has no room for more reasons.
    NoRoom,
    /// Not queued: as many requests wait as may.
    Full,
}

/// Whether every task that `req` repairs is one that `other` repairs too.
fn repairs_within(req: &PlanRequest, other: &PlanRequest) -> bool {
    let theirs = other.replace_targets();
    req.is_repair() && req.replace_targets().iter().all(|t| theirs.contains(t))
}

/// Whether the two ask for the same thing of the same cluster, both as `kind` says.
fn same_cluster(a: &PlanRequest, b: &PlanRequest, kind: fn(&PlanKind) -> bool) -> bool {
    kind(&a.kind) && kind(&b.kind) && a.cluster_name() == b.cluster_name()
}

fn is_replan(kind: &PlanKind) -> bool {
    matches!(kind, PlanKind::OverseerReplan)
}

/// Whether `running` already does what `req` asks. A re-plan is never covered: the running one
/// has read its instructions, so new ones wait for the next session.
fn covers(running: &PlanRequest, req: &PlanRequest) -> bool {
    same_cluster(running, req, PlanKind::is_fill)
        || same_cluster(running, req, PlanKind::is_unblock)
        || repairs_within(req, running)
}

/// Adds `reason` to a waiting request, unless it says so already. `false`: there is no room.
fn add_reason(waiting: &mut PlanRequest, reason: &str) -> bool {
    let reason = reason.trim();
    if waiting.reason.contains(reason) {
        return true;
    }
    if waiting.reason.chars().count() + reason.chars().count() > MAX_REASONS_CHARS {
        return false;
    }
    waiting.reason.push_str("\n\n");
    waiting.reason.push_str(reason);
    true
}

/// Whether a refill has waited so long that it goes first.
fn waited_long(p: &PlanRequest, now: i64) -> bool {
    (p.is_fill() || p.is_unblock()) && now.saturating_sub(p.created_at) >= REFILL_WAITS_MS
}

/// Queues a request, or says why not. Fill and Unblock are kept once per cluster,
/// as last asked but from when they were first asked; an overseer's re-plan once per
/// cluster beside the running
/// one; a repair joins one that waits for its tasks, and reissues share a session up to
/// [`MAX_REPAIRS`] tasks. With the queue full, an order of the overseer takes the place of a
/// refill that has not waited long; else it is refused, and the caller records it and releases the
/// tasks held for it. The queue never exceeds `limits.plan_queue_max`.
pub(super) fn enqueue(
    pending: &mut Vec<PlanRequest>,
    running: &HashMap<String, PlanRequest>,
    req: PlanRequest,
    now: i64,
    limits: &FlowLimits,
) -> Queued {
    pending.retain(|p| !p.is_expired(now));
    if running.values().any(|r| covers(r, &req)) {
        return Queued::Running;
    }
    for p in pending.iter_mut() {
        let same = same_cluster(p, &req, PlanKind::is_fill) || same_cluster(p, &req, PlanKind::is_unblock);
        if same {
            let asked = p.created_at;
            *p = PlanRequest { created_at: asked, ..req };
            return Queued::Joined;
        }
        if same_cluster(p, &req, is_replan) || repairs_within(&req, p) {
            return if add_reason(p, &req.reason) { Queued::Joined } else { Queued::NoRoom };
        }
    }
    if let PlanKind::Reissue { targets: new } = &req.kind {
        for p in pending.iter_mut() {
            let PlanKind::Reissue { targets } = &p.kind else { continue };
            let mut all = targets.clone();
            all.extend(new.iter().filter(|t| !targets.contains(t)).cloned());
            if all.len() <= MAX_REPAIRS && add_reason(p, &req.reason) {
                p.kind = PlanKind::Reissue { targets: all };
                return Queued::Joined;
            }
        }
    }
    if pending.len() >= limits.plan_queue_max.max(1) {
        let gives_way = |kind: fn(&PlanRequest) -> bool| pending.iter().position(|p| kind(p) && !waited_long(p, now));
        let refill = req.is_fill() || req.is_unblock();
        let Some(i) =
            gives_way(PlanRequest::is_fill).or_else(|| gives_way(PlanRequest::is_unblock)).filter(|_| !refill)
        else {
            return Queued::Full;
        };
        pending.remove(i);
    }
    pending.push(req);
    Queued::Waiting { behind: pending.len() - 1 }
}

/// Picks the next request to plan: a refill that has waited long, then the most urgent kind, then
/// the oldest. Fill only when fills are allowed and none runs for the same cluster; beside another
/// cluster's it must leave a planner free for what is more urgent. Not a re-plan for a cluster
/// that one is running for, nor a repair of a task under repair; and nothing when every planner is
/// busy.
pub(super) fn pick_pending(
    pending: &mut Vec<PlanRequest>,
    running: &HashMap<String, PlanRequest>,
    now: i64,
    limits: &FlowLimits,
    allow_fill: bool,
) -> Option<usize> {
    pending.retain(|p| !p.is_expired(now));
    if running.len() >= limits.max_planners() {
        return None;
    }
    let fill_ok = |p: &PlanRequest| {
        let mut fills = running.values().filter(|r| r.is_fill()).peekable();
        allow_fill
            && (fills.peek().is_none()
                || running.len() + 1 < limits.max_planners() && !fills.any(|r| same_cluster(p, r, PlanKind::is_fill)))
    };
    let waits_for = |p: &PlanRequest, r: &PlanRequest| {
        let theirs = r.replace_targets();
        same_cluster(p, r, is_replan) || p.replace_targets().iter().any(|t| theirs.contains(t))
    };
    pending
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.is_fill() || fill_ok(p))
        .filter(|(_, p)| !running.values().any(|r| waits_for(p, r)))
        .min_by_key(|(i, p)| (!waited_long(p, now), p.kind.rank(), *i))
        .map(|(i, _)| i)
}

/// The planner sessions that run now, and what each planner plans.
#[derive(Default)]
pub(super) struct Pool {
    sessions: JoinSet<Result<Ended, PlanError>>,
    pub(super) running: HashMap<String, PlanRequest>,
    /// Whose session each task is: a session that panicked cannot say it itself.
    planners: HashMap<Id, String>,
}

/// A planner session that ended: whose, what it planned and how it went.
pub(super) type EndedPlan = (String, PlanRequest, Result<Result<Ended, PlanError>, JoinError>);

impl Pool {
    pub(super) fn has_room(&self, limits: &FlowLimits) -> bool {
        self.running.len() < limits.max_planners()
    }

    pub(super) fn start(
        &mut self,
        planner: String,
        request: PlanRequest,
        session: impl Future<Output = Result<Ended, PlanError>> + Send + 'static,
    ) {
        let task = self.sessions.spawn(session);
        self.planners.insert(task.id(), planner.clone());
        self.running.insert(planner, request);
    }

    /// Waits for the next session to end and frees its planner, however it ended. `None` when no
    /// session runs. Dropped while it waits, it loses nothing.
    pub(super) async fn next_ended(&mut self) -> Option<EndedPlan> {
        let (id, ended) = match self.sessions.join_next_with_id().await? {
            Ok((id, ended)) => (id, Ok(ended)),
            Err(e) => (e.id(), Err(e)),
        };
        let planner = self.planners.remove(&id)?;
        let request = self.running.remove(&planner)?;
        Some((planner, request, ended))
    }
}

fn shown_key(run_id: i64) -> String {
    format!("plan_queue.{run_id}")
}

/// What the planners do and what waits for them, a line each, for the overseer's digest.
pub(super) fn shown(pending: &[PlanRequest], running: &HashMap<String, PlanRequest>) -> String {
    let line = |state: &str, r: &PlanRequest| {
        let about = match (&r.kind, r.cluster_name()) {
            (PlanKind::Split { .. } | PlanKind::Reissue { .. }, _) => format!(" of {}", r.replace_targets().join(", ")),
            (_, Some(cluster)) => format!(" for `{cluster}`"),
            _ => String::new(),
        };
        format!("- {state}: {}{about}: {}\n", r.kind.name(), quote(&r.reason, SHOWN_REASON_CHARS))
    };
    let mut planners: Vec<(&String, &PlanRequest)> = running.iter().collect();
    planners.sort_by_key(|(id, _)| *id);
    planners.into_iter().map(|(_, r)| line("running", r)).chain(pending.iter().map(|r| line("waiting", r))).collect()
}

/// Keeps [`shown`] where the overseer's digest finds it: the queue itself lives in the pool.
pub(super) async fn publish(ctx: &RunCtx, shown: &str) {
    if let Err(e) = ctx.store.set_meta(&shown_key(ctx.run_id), shown).await {
        tracing::warn!(error = %e, "could not record the plan queue");
    }
}

/// The plans that run and wait, a line each; empty when there are none.
pub(crate) async fn queued_plans(ctx: &RunCtx) -> String {
    ctx.store.meta(&shown_key(ctx.run_id)).await.ok().flatten().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    fn replan(cluster: &str, reason: &str) -> PlanRequest {
        PlanRequest { cluster: Some(cluster.into()), ..PlanRequest::overseer(reason) }
    }

    fn limits() -> FlowLimits {
        FlowLimits { plan_queue_max: 4, plan_max_planners: 3, ..FlowLimits::default() }
    }

    #[test]
    fn a_clusters_replans_share_one_waiting_request_beside_the_running_one() {
        let limits = limits();
        let mut running = HashMap::from([("master-plan".to_owned(), replan("core", "first"))]);
        let mut pending = Vec::new();
        assert_eq!(enqueue(&mut pending, &running, replan("core", "add X"), 1, &limits), Queued::Waiting { behind: 0 });
        assert_eq!(enqueue(&mut pending, &running, replan("core", "add Y"), 2, &limits), Queued::Joined);
        assert_eq!(enqueue(&mut pending, &running, replan("core", "add X"), 3, &limits), Queued::Joined);
        assert_eq!(pending[0].reason, "add X\n\nadd Y", "each reason once");
        assert_eq!(enqueue(&mut pending, &running, replan("study", "Z"), 4, &limits), Queued::Waiting { behind: 1 });
        let long = "w".repeat(MAX_REASONS_CHARS);
        assert_eq!(enqueue(&mut pending, &running, replan("core", &long), 5, &limits), Queued::NoRoom);
        assert_eq!(pending.len(), 2);

        let i = pick_pending(&mut pending, &running, 6, &limits, true).unwrap();
        assert_eq!(pending[i].cluster_name(), Some("study"), "core's next plan waits for its running one");
        running.clear();
        assert_eq!(pick_pending(&mut pending, &running, 6, &limits, true), Some(0));
    }

    #[test]
    fn reissues_that_wait_share_one_session_of_at_most_five_tasks() {
        let limits = limits();
        let mut running = HashMap::from([("master-plan".to_owned(), PlanRequest::reissue(&["T-001"], "r1"))]);
        let mut pending = Vec::new();
        let again = PlanRequest::reissue(&["T-001"], "again");
        assert_eq!(enqueue(&mut pending, &running, again, 1, &limits), Queued::Running);
        assert!(pending.is_empty(), "a repair at work is not queued again");
        for i in 2..=7 {
            let req = PlanRequest::reissue(&[format!("T-00{i}")], format!("mend {i}"));
            let queued = enqueue(&mut pending, &running, req, 1, &limits);
            assert_eq!(matches!(queued, Queued::Waiting { .. }), i == 2 || i == 7, "{i}: {queued:?}");
        }
        assert_eq!(pending[0].replace_targets(), ["T-002", "T-003", "T-004", "T-005", "T-006"]);
        assert!(pending[0].reason.contains("mend 2") && pending[0].reason.contains("mend 6"));
        assert_eq!(pending[1].replace_targets(), ["T-007"]);
        // A split of a task whose repair waits joins it, and a repair of a task to be split too.
        assert_eq!(enqueue(&mut pending, &running, PlanRequest::split("T-003", "halve"), 1, &limits), Queued::Joined);
        assert_eq!(pending.len(), 2);
        assert!(pending[0].reason.ends_with("halve"));

        // While one session repairs a task, no other starts on it.
        running.insert("master-plan-2".into(), PlanRequest::split("T-006", "s"));
        assert_eq!(pick_pending(&mut pending, &running, 2, &limits, true), Some(1));
    }

    #[test]
    fn a_refill_that_waited_five_minutes_goes_before_every_replan() {
        let limits = limits();
        let none = HashMap::new();
        let fill = |now: i64| PlanRequest::fill("study", "idle", 8, 2, &limits, now);
        let mut pending = Vec::new();
        assert_eq!(enqueue(&mut pending, &none, fill(0), 0, &limits), Queued::Waiting { behind: 0 });
        for cluster in ["core", "web", "api"] {
            enqueue(&mut pending, &none, replan(cluster, "more"), 0, &limits);
        }
        // The feeder asks again: the refill keeps its place and lives longer.
        assert_eq!(enqueue(&mut pending, &none, fill(4 * MIN), 4 * MIN, &limits), Queued::Joined);
        let i = pick_pending(&mut pending, &none, 4 * MIN, &limits, true).unwrap();
        assert!(!pending[i].is_fill(), "re-plans first, for five minutes");
        let i = pick_pending(&mut pending, &none, 5 * MIN, &limits, true).unwrap();
        assert!(pending[i].is_fill());
        assert!(!pending[i].is_expired(11 * MIN), "the second ask renewed it");
        // The queue is full: an order takes a young refill's place, not that of one whose turn it is.
        let order = || PlanRequest::split("T-001", "s");
        assert_eq!(enqueue(&mut pending.clone(), &none, order(), 5 * MIN, &limits), Queued::Full);
        assert_eq!(enqueue(&mut pending, &none, order(), 4 * MIN, &limits), Queued::Waiting { behind: 3 });
        assert!(!pending.iter().any(PlanRequest::is_fill));
    }

    #[test]
    fn the_shown_queue_says_what_runs_and_what_waits() {
        let running =
            HashMap::from([("master-plan".to_owned(), PlanRequest::reissue(&["T-001", "T-002"], "mend\nit"))]);
        assert_eq!(
            shown(&[replan("core", "add X"), PlanRequest::overseer("all")], &running),
            "- running: Reissue of T-001, T-002: \"mend\\nit\"\n- waiting: OverseerReplan for `core`: \"add X\"\n\
             - waiting: OverseerReplan: \"all\"\n"
        );
    }
}
