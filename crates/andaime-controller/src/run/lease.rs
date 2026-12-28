//! The one occupancy oracle: which tasks hold or occupy their lease now and who blocks whom.
//! Dispatch, the feeder, gate ordering, the pool balancer, supervisor resume, the digest and the
//! planner packet all build the same [`Occupancy`] from the same inputs.

use super::control::quote;
use andaime_store::lease::{Lease, LeasePolicy, hard_conflict, merge_risk};
use andaime_store::{AgentRow, AgentState, TaskRow, TaskState};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

/// How many blockers / merge risks and scopes one task's blocker note lists.
const NOTE_LISTED: usize = 4;
/// How many characters one quoted scope in a blocker note may take.
const NOTE_SCOPE_CHARS: usize = 80;

/// The occupancy snapshot of one scheduling decision.
#[allow(dead_code, reason = "the cached paused/working sets are read by holds/occupies in tests and later slices")]
pub(crate) struct Occupancy<'a> {
    paused: HashSet<String>,
    working: &'a HashSet<String>,
    policy: LeasePolicy,
    leases: HashMap<&'a str, Lease>,
    /// Tasks whose claims are active now, in task order; `hold` appends picks of one pass.
    held: Vec<(&'a TaskRow, Lease)>,
}

/// How a task occupies its lease right now, for consumers that must tell running work from a
/// mere reservation (gate admission yields reservations instead of deadlocking them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "public oracle read by gate admission and tests")]
pub(crate) enum HoldKind {
    /// Actively executing work: a live session still works on the task, or it is Running with
    /// an owner that is not paused/stopped. Its hard claims block other work and gate admission.
    Executing,
    /// A reservation only: in the gate or sent back without a live session. It still holds
    /// against dispatch while its work waits, but gate admission lets queued gate work go first.
    Reserved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "included in BlockerRef diagnostics")]
pub(crate) enum ConflictKind {
    Hard,
    MergeRisk,
}

#[derive(Clone, Debug)]
#[allow(dead_code, reason = "kept for gate/attempt selection and diagnostics")]
pub(crate) struct BlockerRef<'a> {
    pub holder: &'a TaskRow,
    pub kind: ConflictKind,
    /// `blocking_entries` (Hard) or overlapping write raws (MergeRisk); empty means any file.
    pub scopes: Vec<String>,
}

impl<'a> Occupancy<'a> {
    /// Builds the snapshot from the run's tasks and agents: paused/stopped agents hold nothing,
    /// and a task a live session still works on occupies its lease.
    pub(crate) fn of(
        tasks: &'a [TaskRow],
        agents: &[AgentRow],
        working: &'a HashSet<String>,
        policy: LeasePolicy,
    ) -> Self {
        let paused: HashSet<String> = agents
            .iter()
            .filter(|a| matches!(a.state, AgentState::Paused | AgentState::Stopped))
            .map(|a| a.id.clone())
            .collect();
        Self::build(tasks, paused, working, policy)
    }

    /// Builds the snapshot with an explicit set of paused/stopped agent ids.
    pub(crate) fn of_paused(
        tasks: &'a [TaskRow],
        paused: HashSet<&str>,
        working: &'a HashSet<String>,
        policy: LeasePolicy,
    ) -> Self {
        let paused: HashSet<String> = paused.into_iter().map(str::to_owned).collect();
        Self::build(tasks, paused, working, policy)
    }

    fn build(tasks: &'a [TaskRow], paused: HashSet<String>, working: &'a HashSet<String>, policy: LeasePolicy) -> Self {
        let leases: HashMap<&'a str, Lease> =
            tasks.iter().map(|t| (t.id.as_str(), Lease::of_task(t, policy))).collect();
        let holds = |t: &TaskRow| {
            let Some(lease) = leases.get(t.id.as_str()) else { return false };
            !lease.read_only && holds_by_state(t, &paused)
        };
        let held = tasks
            .iter()
            .filter_map(|t| {
                let lease = leases.get(t.id.as_str())?;
                let occupies = holds(t) || (!lease.read_only && !is_terminal(t.state) && working.contains(&t.id));
                occupies.then(|| (t, lease.clone()))
            })
            .collect();
        Self { paused, working, policy, leases, held }
    }

    /// The effective lease of `task` under the snapshot's policy.
    pub(crate) fn lease(&self, task: &TaskRow) -> Lease {
        self.leases.get(task.id.as_str()).cloned().unwrap_or_else(|| Lease::of_task(task, self.policy))
    }

    /// State rule only: declares a lease and is Running with an owner not paused/stopped, or
    /// Gate/SentBack.
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn holds(&self, task: &TaskRow) -> bool {
        let lease = self.lease(task);
        !lease.read_only && holds_by_state(task, &self.paused)
    }

    /// [`Occupancy::holds`] or a live session still works on the task (a terminal task's stale
    /// session entry holds nothing).
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn occupies(&self, task: &TaskRow) -> bool {
        self.hold_kind(task).is_some()
    }

    /// How `task` occupies its lease now: actively [`HoldKind::Executing`], a
    /// [`HoldKind::Reserved`] gate/sent-back reservation, or `None`.
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn hold_kind(&self, task: &TaskRow) -> Option<HoldKind> {
        let lease = self.lease(task);
        if lease.read_only {
            return None;
        }
        if !is_terminal(task.state) && self.working.contains(&task.id) {
            return Some(HoldKind::Executing);
        }
        if !holds_by_state(task, &self.paused) {
            return None;
        }
        Some(if task.state == TaskState::Running { HoldKind::Executing } else { HoldKind::Reserved })
    }

    /// Whether `task` is actively executing its lease (not merely a gate/sent-back reservation).
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn executing(&self, task: &TaskRow) -> bool {
        self.hold_kind(task) == Some(HoldKind::Executing)
    }

    /// Whether `task` occupies its lease only as a reservation (gate or sent back, no live session).
    #[allow(dead_code, reason = "part of the public oracle, exercised by tests and later slices")]
    pub(crate) fn reserved(&self, task: &TaskRow) -> bool {
        self.hold_kind(task) == Some(HoldKind::Reserved)
    }

    /// Adds a task just picked in this pass (idempotent; SentBack is already in `held`). A
    /// read-only task holds nothing and is not added.
    pub(crate) fn hold(&mut self, task: &'a TaskRow) {
        if self.held.iter().any(|(h, _)| h.id == task.id) {
            return;
        }
        let lease = self.lease(task);
        if lease.read_only {
            return;
        }
        self.held.push((task, lease));
    }

    /// Active holders whose lease hard-conflicts with `task`'s lease (never itself). Hard
    /// conflicts only: optimistic write overlap is in [`Occupancy::merge_risks`], not here.
    /// Gate/sent-back reservations are included (they still hold against dispatch); callers
    /// that need to yield to queued gate work check [`Occupancy::hold_kind`]/[`Occupancy::executing`].
    pub(crate) fn blockers(&self, task: &TaskRow) -> Vec<BlockerRef<'a>> {
        let waiter = self.lease(task);
        if waiter.read_only {
            return Vec::new();
        }
        self.held
            .iter()
            .filter(|(holder, lease)| holder.id != task.id && hard_conflict(lease, &waiter))
            .map(|(holder, lease)| BlockerRef {
                holder,
                kind: ConflictKind::Hard,
                scopes: lease.blocking_entries(&waiter),
            })
            .collect()
    }

    /// First hard blocker, if any (the old `lease_conflict` answer).
    pub(crate) fn conflict(&self, task: &TaskRow) -> Option<&'a TaskRow> {
        self.blockers(task).first().map(|b| b.holder)
    }

    /// Active holders whose writes overlap `task`'s writes without a hard conflict (the soft
    /// merge risk, using the refined write overlap; never a hard conflict). Reservations in the
    /// gate or sent back are included because their branches still merge.
    pub(crate) fn merge_risks(&self, task: &TaskRow) -> Vec<BlockerRef<'a>> {
        let waiter = self.lease(task);
        if waiter.read_only {
            return Vec::new();
        }
        self.held
            .iter()
            .filter(|(holder, lease)| holder.id != task.id && merge_risk(lease, &waiter))
            .map(|(holder, lease)| BlockerRef {
                holder,
                kind: ConflictKind::MergeRisk,
                scopes: lease.overlapping_writes(&waiter),
            })
            .collect()
    }
}

fn is_terminal(state: TaskState) -> bool {
    matches!(state, TaskState::Merged | TaskState::Replaced)
}

fn holds_by_state(task: &TaskRow, paused: &HashSet<String>) -> bool {
    match task.state {
        TaskState::Running => !task.owner.as_deref().is_some_and(|owner| paused.contains(owner)),
        TaskState::Gate | TaskState::SentBack => true,
        _ => false,
    }
}

/// Whether a task has a lease to respect (not read-only research).
pub fn declares_lease(t: &TaskRow, policy: LeasePolicy) -> bool {
    Lease::of_task(t, policy).declares()
}

/// Whether a task's work holds its lease: it declares one, is running with an owner not
/// paused/stopped, in the gate or sent back.
pub fn holds_lease(t: &TaskRow, paused: &HashSet<&str>, policy: LeasePolicy) -> bool {
    if !declares_lease(t, policy) {
        return false;
    }
    match t.state {
        TaskState::Running => !t.owner.as_deref().is_some_and(|owner| paused.contains(owner)),
        TaskState::Gate | TaskState::SentBack => true,
        _ => false,
    }
}

/// Whether `t` occupies its lease now: [`holds_lease`] or a live session still working on it
/// (a terminal task's stale `working` entry holds nothing).
pub fn occupies(t: &TaskRow, paused: &HashSet<&str>, working: &HashSet<String>, policy: LeasePolicy) -> bool {
    holds_lease(t, paused, policy) || (declares_lease(t, policy) && !is_terminal(t.state) && working.contains(&t.id))
}

/// Whether `t`'s lease is held by actively executing work: a live session still works on it
/// (unless its row is terminal), or it is Running with an owner not paused/stopped. A gate or
/// sent-back row without a live session is a reservation only and returns `false`; so does a
/// read-only or unheld task. Gate admission uses this to let queued gate work pass reservations.
#[must_use]
pub fn executes_lease(t: &TaskRow, paused: &HashSet<&str>, working: &HashSet<String>, policy: LeasePolicy) -> bool {
    if !declares_lease(t, policy) {
        return false;
    }
    if !is_terminal(t.state) && working.contains(&t.id) {
        return true;
    }
    t.state == TaskState::Running && !t.owner.as_deref().is_some_and(|owner| paused.contains(owner))
}

/// The task whose lease hard-conflicts with `task`'s and occupies it now, if any.
#[must_use]
pub fn lease_conflict(
    task: &TaskRow,
    tasks: &[TaskRow],
    paused: &HashSet<&str>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> Option<String> {
    let occ = Occupancy::of_paused(tasks, paused.clone(), working, policy);
    occ.conflict(task).map(|holder| holder.id.clone())
}

/// Quoted scopes for a blocker note, capped and marked as data.
fn scopes_note(scopes: &[String]) -> String {
    if scopes.is_empty() {
        return "any file".to_owned();
    }
    let mut out: Vec<String> = scopes.iter().take(NOTE_LISTED).map(|s| quote(s, NOTE_SCOPE_CHARS)).collect();
    if scopes.len() > NOTE_LISTED {
        out.push("…".to_owned());
    }
    out.join(", ")
}

/// The hard-blocker and merge-risk notes appended to one task line in the planner packet.
/// Empty when the task has neither. Both lists and their scopes are capped.
pub(crate) fn blockers_note(occ: &Occupancy<'_>, t: &TaskRow) -> String {
    let mut out = String::new();
    let hard = occ.blockers(t);
    for blocker in hard.iter().take(NOTE_LISTED) {
        let _ = write!(out, "; blocked by {} on {}", blocker.holder.id, scopes_note(&blocker.scopes));
    }
    if hard.len() > NOTE_LISTED {
        let _ = write!(out, "; and {} more blockers", hard.len() - NOTE_LISTED);
    }
    let risks = occ.merge_risks(t);
    for risk in risks.iter().take(NOTE_LISTED) {
        let _ = write!(out, "; merge risk with {} on {}", risk.holder.id, scopes_note(&risk.scopes));
    }
    if risks.len() > NOTE_LISTED {
        let _ = write!(out, "; and {} more merge risks", risks.len() - NOTE_LISTED);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::TaskData;
    use serde_json::json;

    fn task(id: &str, state: TaskState, files: &[&str]) -> TaskRow {
        TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: "build".into(),
            title: id.into(),
            kind: "build".into(),
            priority: "normal".into(),
            state,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..TaskData::default() },
        }
    }

    fn agent(id: &str, state: AgentState) -> AgentRow {
        AgentRow {
            id: id.into(),
            run_id: 1,
            cluster: "build".into(),
            role: "builder".into(),
            state,
            updated_at: 0,
            worker_id: None,
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: json!({}),
            origin: andaime_store::AgentOrigin::Configured,
        }
    }

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn occupancy_follows_state_owner_and_live_sessions() {
        let mut running = task("T-001", TaskState::Running, &["src/**"]);
        running.owner = Some("builder-01".into());
        let ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
        let active = agent("builder-01", AgentState::Idle);
        let paused = agent("builder-01", AgentState::Paused);
        let working = set(&[]);
        let policy = LeasePolicy::Legacy;
        let tasks = [running.clone(), ready.clone()];
        let active_agents = [active.clone()];
        let paused_agents = [paused.clone()];

        let occ = Occupancy::of(&tasks, &active_agents, &working, policy);
        assert!(occ.holds(&running) && occ.occupies(&running));
        assert!(occ.conflict(&ready).is_some());
        let occ = Occupancy::of(&tasks, &paused_agents, &working, policy);
        assert!(!occ.holds(&running) && !occ.occupies(&running));
        assert!(occ.conflict(&ready).is_none(), "a paused owner's running task holds nothing");
        let live = set(&["T-001"]);
        let occ = Occupancy::of(&tasks, &paused_agents, &live, policy);
        assert!(!occ.holds(&running) && occ.occupies(&running), "a live session still works on it");
        assert!(occ.conflict(&ready).is_some());
        // Gate and sent-back work always holds.
        for state in [TaskState::Gate, TaskState::SentBack] {
            let held = task("T-003", state, &["src/**"]);
            let held_tasks = [held.clone(), ready.clone()];
            let occ = Occupancy::of(&held_tasks, &active_agents, &working, policy);
            assert!(occ.holds(&held) && occ.conflict(&ready).is_some());
        }
        // Read-only research never holds or waits.
        let mut research = task("T-004", TaskState::Running, &[]);
        research.kind = "research".into();
        let active_work = set(&["T-004"]);
        let agents = [active];
        let tasks = [research.clone(), ready.clone()];
        let occ = Occupancy::of(&tasks, &agents, &active_work, policy);
        assert!(!occ.holds(&research) && !occ.occupies(&research) && occ.conflict(&ready).is_none());
        assert!(occ.blockers(&research).is_empty());
    }

    #[test]
    fn optimistic_overlaps_are_merge_risks_not_blockers() {
        let mut holder = task("T-001", TaskState::Running, &["src/**"]);
        holder.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        holder.owner = Some("builder-01".into());
        let mut ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
        ready.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        let agents = [agent("builder-01", AgentState::Idle)];
        let none = set(&[]);
        let tasks = [holder, ready.clone()];
        let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Optimistic);
        assert!(occ.blockers(&ready).is_empty());
        assert!(occ.merge_risks(&ready).len() == 1);
        // Under Legacy the same rows are serial and hard-conflict.
        let mut holder = task("T-001", TaskState::Running, &["src/**"]);
        holder.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        holder.owner = Some("builder-01".into());
        let mut ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
        ready.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        let tasks = [holder, ready.clone()];
        let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Legacy);
        assert!(occ.merge_risks(&ready).is_empty());
        assert!(occ.conflict(&ready).is_some());
    }

    #[test]
    fn blockers_note_quotes_and_caps_scopes_and_holders() {
        let mut holder = task("T-001", TaskState::Running, &["src/**", "docs/**"]);
        holder.owner = Some("builder-01".into());
        let ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
        let agents = [agent("builder-01", AgentState::Idle)];
        let none = set(&[]);
        let tasks = [holder, ready.clone()];
        let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Legacy);
        assert_eq!(blockers_note(&occ, &ready), "; blocked by T-001 on \"src/**\"");
        let mut any = task("T-009", TaskState::Gate, &[]);
        any.owner = None;
        let waiting = task("T-010", TaskState::Ready, &["src/a.rs"]);
        let tasks = [any, waiting.clone()];
        let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Legacy);
        assert_eq!(blockers_note(&occ, &waiting), "; blocked by T-009 on any file");
    }

    #[test]
    fn hold_kind_distinguishes_executing_work_from_gate_and_sent_back_reservations() {
        let none = set(&[]);
        let policy = LeasePolicy::Legacy;
        let paused_refs: HashSet<&str> = ["builder-01"].into_iter().collect();
        let ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
        let mut running = task("T-001", TaskState::Running, &["src/**"]);
        running.owner = Some("builder-01".into());
        let tasks = [running.clone(), ready.clone()];
        let active = [agent("builder-01", AgentState::Idle)];
        let paused = [agent("builder-01", AgentState::Paused)];
        let stopped = [agent("builder-01", AgentState::Stopped)];

        // Running with a working owner is executing.
        let occ = Occupancy::of(&tasks, &active, &none, policy);
        assert_eq!(occ.hold_kind(&running), Some(HoldKind::Executing));
        assert!(occ.executing(&running) && !occ.reserved(&running));
        // A paused or stopped owner without a live session holds nothing.
        for agents in [&paused[..], &stopped[..]] {
            let occ = Occupancy::of(&tasks, agents, &none, policy);
            assert_eq!(occ.hold_kind(&running), None);
            assert!(!occ.executing(&running) && !occ.occupies(&running));
            assert!(occ.blockers(&ready).is_empty());
            assert!(!executes_lease(&running, &paused_refs, &none, policy));
        }
        // A live session still working on it holds as executing, even with a paused owner.
        let live = set(&["T-001"]);
        let occ = Occupancy::of_paused(&tasks, paused_refs.clone(), &live, policy);
        assert_eq!(occ.hold_kind(&running), Some(HoldKind::Executing));
        assert!(occ.conflict(&ready).is_some());
        assert!(executes_lease(&running, &paused_refs, &live, policy));

        // Gate and sent-back rows are reservations: they block dispatch hard conflicts but are
        // not executing, whatever the owner's state, and a live session turns them executing.
        for state in [TaskState::Gate, TaskState::SentBack] {
            let mut held = task("T-003", state, &["src/**"]);
            held.owner = Some("builder-01".into());
            let tasks = [held.clone(), ready.clone()];
            let occ = Occupancy::of_paused(&tasks, paused_refs.clone(), &none, policy);
            assert_eq!(occ.hold_kind(&held), Some(HoldKind::Reserved));
            assert!(occ.holds(&held) && occ.occupies(&held));
            assert!(!occ.executing(&held) && occ.reserved(&held));
            assert!(occ.conflict(&ready).is_some(), "a reservation still blocks dispatch");
            assert!(holds_lease(&held, &paused_refs, policy));
            assert!(occupies(&held, &paused_refs, &none, policy));
            assert!(!executes_lease(&held, &paused_refs, &none, policy));
            let work = set(&["T-003"]);
            let live = Occupancy::of_paused(&tasks, paused_refs.clone(), &work, policy);
            assert_eq!(live.hold_kind(&held), Some(HoldKind::Executing));
            assert!(executes_lease(&held, &paused_refs, &work, policy));
        }
    }

    #[test]
    fn terminal_working_entries_are_stale_and_do_not_hold_the_lease() {
        let policy = LeasePolicy::Legacy;
        let paused: HashSet<&str> = HashSet::new();
        let ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
        for state in [TaskState::Merged, TaskState::Replaced] {
            let terminal = task("T-001", state, &["src/**"]);
            let work = set(&["T-001"]);
            let tasks = [terminal.clone(), ready.clone()];
            let occ = Occupancy::of_paused(&tasks, paused.clone(), &work, policy);
            assert_eq!(occ.hold_kind(&terminal), None, "{state}");
            assert!(!occ.occupies(&terminal), "{state}");
            assert!(occ.blockers(&ready).is_empty(), "{state}");
            assert!(!occupies(&terminal, &paused, &work, policy), "{state}");
            assert!(!executes_lease(&terminal, &paused, &work, policy), "{state}");
        }
        // A non-terminal working entry (even Ready or Paused) still holds its lease.
        let ready_work = set(&["T-002"]);
        assert!(occupies(&ready, &paused, &ready_work, policy));
        let mut paused_row = task("T-003", TaskState::Paused, &["src/**"]);
        paused_row.owner = Some("builder-01".into());
        let paused_work = set(&["T-003"]);
        let pair = [paused_row.clone(), ready.clone()];
        let occ = Occupancy::of_paused(&pair, paused.clone(), &paused_work, policy);
        assert_eq!(occ.hold_kind(&paused_row), Some(HoldKind::Executing));
        assert!(occ.conflict(&ready).is_some(), "a winding-down session still writes");
    }

    #[test]
    fn optimistic_research_with_files_is_read_only_while_legacy_and_exclusive_research_still_hold() {
        let none = set(&[]);
        let mut research = task("T-001", TaskState::Running, &["docs/**"]);
        research.kind = "research".into();
        research.owner = Some("builder-01".into());
        let mut build = task("T-002", TaskState::Ready, &["docs/a.md"]);
        build.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        let agents = [agent("builder-01", AgentState::Idle)];
        let tasks = [research.clone(), build.clone()];

        let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Optimistic);
        assert!(!occ.holds(&research) && !occ.occupies(&research));
        assert!(occ.blockers(&build).is_empty() && occ.merge_risks(&build).is_empty());
        let legacy = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Legacy);
        assert!(legacy.holds(&research) && legacy.executing(&research));
        assert!(legacy.conflict(&build).is_some(), "Legacy keeps research files hard");

        // An explicit exclusive scope stays hard under the optimistic policy.
        let mut exclusive = research.clone();
        exclusive.data.exclusive = vec!["resource:db".into()];
        build.data.exclusive = vec!["resource:db".into()];
        let pair = [exclusive.clone(), build.clone()];
        let occ = Occupancy::of(&pair, &agents, &none, LeasePolicy::Optimistic);
        assert!(occ.holds(&exclusive) && occ.executing(&exclusive));
        assert!(occ.conflict(&build).is_some());
    }

    #[test]
    fn merge_risks_use_refined_write_overlap_for_disjoint_optimistic_globs() {
        let none = set(&[]);
        let mut holder = task("T-001", TaskState::Running, &["src/*.py"]);
        holder.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        holder.owner = Some("builder-01".into());
        let mut disjoint = task("T-002", TaskState::Ready, &["src/*.rs"]);
        disjoint.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        let mut overlap = task("T-003", TaskState::Ready, &["src/**"]);
        overlap.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        let agents = [agent("builder-01", AgentState::Idle)];
        let tasks = [holder.clone(), disjoint.clone(), overlap.clone()];
        let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Optimistic);
        assert!(occ.merge_risks(&disjoint).is_empty(), "disjoint suffixes are not merge risk");
        let risks = occ.merge_risks(&overlap);
        assert_eq!(risks.len(), 1);
        assert_eq!(risks[0].scopes, ["src/*.py"]);
        assert!(occ.blockers(&overlap).is_empty(), "soft overlap is not a hard blocker");
    }
}
