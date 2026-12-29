//! The Tasks page: the graph's tasks and their counts, and one of them in detail.

use super::agents::{StatusBlock, status_block};
use super::gate::{GateView, gate_columns, gate_row};
use super::{cluster_name, pools};
use crate::panel::{PanelState, day_start};
use crate::run::RunCtx;
use crate::run::api::{GATE_ROWS, HISTORY, TASK_PAGE};
use andaime_agent::{Priority, SchedulerSnapshot};
use andaime_store::{StoreError, TaskState, now_ms};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Build,
    Research,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TaskRow {
    pub id: String,
    pub title: String,
    pub cluster: String,
    /// At most six characters, for graph nodes.
    pub cluster_short: String,
    pub kind: TaskKind,
    pub state: TaskState,
    pub priority: Priority,
    pub owner: Option<String>,
    pub deps: Vec<String>,
    /// Tasks not merged yet that wait on it, directly or not.
    pub unblocks: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TaskCounts {
    pub total: u32,
    pub merged: u32,
    pub running: u32,
    pub ready: u32,
    pub gate: u32,
    pub waiting: u32,
    /// Paused by the owner or the overseer, or sent back by the gate.
    pub held: u32,
}

/// The request rate on the bulk provider.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Rate {
    pub provider: String,
    pub rps: f64,
    pub max_rps: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TasksPage {
    pub counts: TaskCounts,
    pub tasks: Vec<TaskRow>,
    pub queue: Vec<SchedulerSnapshot>,
    pub rate: Option<Rate>,
    pub gate: GateView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HistoryLine {
    pub at: i64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HelperRef {
    pub id: String,
    pub title: String,
    pub state: TaskState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TaskDetail {
    #[serde(flatten)]
    pub row: TaskRow,
    pub description: String,
    pub contract: String,
    pub done_test: String,
    /// The file lease (`files` globs).
    pub files: Vec<String>,
    /// How the task's `files` are enforced: `serial` (legacy) or `optimistic`.
    pub lease_mode: andaime_store::LeaseMode,
    /// Advisory read intent.
    pub reads: Vec<String>,
    /// Scopes (path globs or `resource:<name>`) that always serialize.
    pub exclusive: Vec<String>,
    /// Files the committed branch actually changed.
    pub actual_files: Vec<String>,
    /// Bumped on every lease change for compare-and-set.
    pub lease_rev: u64,
    /// Commit the task branch was based on, when claimed.
    pub base_sha: String,
    /// `task/T-188 on w-02`, or empty.
    pub worktree: String,
    pub history: Vec<HistoryLine>,
    pub result: Option<StatusBlock>,
    pub tests: Option<andaime_store::TestCounts>,
    /// The task's last finish-time preflight, when it ran; left out when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preflight: Option<andaime_store::Preflight>,
    /// The task that delegated this helper, or empty.
    pub parent: String,
    /// Child helper tasks that have not been replaced (like the Tasks page, replaced rows are
    /// left out), in sequence order.
    pub helpers: Vec<HelperRef>,
}

pub(super) fn priority(text: &str) -> Priority {
    serde_json::from_value(Value::String(text.to_owned())).unwrap_or(Priority::Normal)
}

/// Whether a task still has work ahead of it: not merged and not replaced by other tasks.
fn open(t: &andaime_store::TaskRow) -> bool {
    t.state.is_open()
}

/// How many open tasks wait on each of `tasks`, directly or not. Closed tasks wait on nothing, so
/// the open tasks and the ones asked about are enough. One pass over the graph, dependents
/// first: each task's waiting tasks are a bit set, the union of its dependents' sets and the
/// dependents themselves, so a task reached along two paths counts once.
fn unblocks<'a>(tasks: impl IntoIterator<Item = &'a andaime_store::TaskRow>) -> HashMap<String, u32> {
    let tasks: Vec<&andaime_store::TaskRow> = tasks.into_iter().collect();
    let index: HashMap<&str, usize> = tasks.iter().enumerate().map(|(i, t)| (t.id.as_str(), i)).collect();
    // dependents[i]: the open tasks that wait on task i directly.
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); tasks.len()];
    for (i, t) in tasks.iter().enumerate().filter(|(_, t)| open(t)) {
        for d in &t.deps {
            if let Some(list) = index.get(d.as_str()).and_then(|&j| dependents.get_mut(j)) {
                list.push(i);
            }
        }
    }
    // Kahn's order with every task's dependents before it.
    let mut left: Vec<usize> = dependents.iter().map(Vec::len).collect();
    let mut ready: Vec<usize> = (0..tasks.len()).filter(|&i| left.get(i) == Some(&0)).collect();
    let words = tasks.len().div_ceil(64);
    let mut below: Vec<Vec<u64>> = vec![Vec::new(); tasks.len()];
    while let Some(i) = ready.pop() {
        let mut set = vec![0u64; words];
        for &d in dependents.get(i).map(Vec::as_slice).unwrap_or_default() {
            if let Some(word) = set.get_mut(d / 64) {
                *word |= 1 << (d % 64);
            }
            for (w, b) in set.iter_mut().zip(below.get(d).map(Vec::as_slice).unwrap_or_default()) {
                *w |= b;
            }
        }
        if let Some(slot) = below.get_mut(i) {
            *slot = set;
        }
        for d in tasks.get(i).map(|t| t.deps.as_slice()).unwrap_or_default() {
            // Only edges from open tasks were counted.
            if tasks.get(i).is_some_and(|t| open(t))
                && let Some(&j) = index.get(d.as_str())
                && let Some(n) = left.get_mut(j)
            {
                *n -= 1;
                if *n == 0 {
                    ready.push(j);
                }
            }
        }
    }
    tasks
        .iter()
        .zip(&below)
        .map(|(t, set)| {
            let n: u32 = set.iter().map(|w| w.count_ones()).sum();
            (t.id.clone(), n)
        })
        .collect()
}

fn task_row(t: &andaime_store::TaskRow, unblocks: &HashMap<String, u32>) -> TaskRow {
    let cluster = cluster_name(&t.cluster);
    TaskRow {
        id: t.id.clone(),
        title: t.title.clone(),
        cluster_short: cluster.chars().take(6).collect::<String>().trim_end().to_owned(),
        cluster,
        kind: if t.kind == "research" { TaskKind::Research } else { TaskKind::Build },
        state: t.state,
        priority: priority(&t.priority),
        owner: t.owner.clone(),
        deps: t.deps.clone(),
        unblocks: unblocks.get(&t.id).copied().unwrap_or(0),
    }
}

/// Which tasks a page holds, counting the open ones in plan order and then the merged ones, the
/// last merged first: `offset` tasks skipped, at most `limit` (and [`TASK_PAGE`]). Without a
/// `limit` it holds every open task left, however many: work in hand is never off the page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskPage {
    pub offset: usize,
    pub limit: Option<usize>,
}

/// The tasks a page and the selected task's detail are built from, read once for both.
pub(in crate::run::api) struct TaskList {
    /// Every open task, in plan order.
    open: Vec<andaime_store::TaskRow>,
    /// The merged tasks on the page, the last merged first.
    merged: Vec<andaime_store::TaskRow>,
    /// How many of the page's tasks to pass over, and how many to list.
    skip: usize,
    take: usize,
    /// How many open tasks wait on each of these.
    unblocks: HashMap<String, u32>,
}

impl TaskList {
    pub(in crate::run::api) async fn read(ctx: &RunCtx, page: TaskPage) -> Result<Self, StoreError> {
        let open = ctx.store.open_tasks(ctx.run_id).await?;
        let left = open.len().saturating_sub(page.offset);
        let take = page.limit.map_or(TASK_PAGE.max(left), |l| l.min(TASK_PAGE));
        let merged = match take.saturating_sub(left) {
            0 => Vec::new(),
            n => {
                let past = page.offset.saturating_sub(open.len());
                let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
                ctx.store.merged_tasks(ctx.run_id, count(past), count(n)).await?
            }
        };
        let unblocks = unblocks(open.iter().chain(&merged));
        Ok(Self { open, merged, skip: page.offset, take, unblocks })
    }

    /// The page's tasks, in plan order: the graph draws each column in the order they come, so a
    /// task that merges keeps its place in it.
    fn listed(&self) -> Vec<&andaime_store::TaskRow> {
        let mut listed: Vec<_> = self.open.iter().skip(self.skip).take(self.take).chain(&self.merged).collect();
        listed.sort_by_key(|t| t.seq);
        listed
    }

    fn row(&self, t: &andaime_store::TaskRow) -> TaskRow {
        if self.unblocks.contains_key(&t.id) {
            return task_row(t, &self.unblocks);
        }
        // A task merged long ago, selected but not on the page.
        task_row(t, &unblocks(self.open.iter().chain([t])))
    }
}

/// The run's tasks by state. Replaced tasks left the graph: they are not counted.
fn task_counts(states: Vec<(String, u32)>) -> TaskCounts {
    let mut counts = TaskCounts::default();
    for (state, n) in states {
        match state.parse() {
            Ok(TaskState::Merged) => counts.merged += n,
            Ok(TaskState::Running) => counts.running += n,
            Ok(TaskState::Ready) => counts.ready += n,
            Ok(TaskState::Gate) => counts.gate += n,
            Ok(TaskState::Waiting) => counts.waiting += n,
            Ok(TaskState::Paused | TaskState::SentBack) => counts.held += n,
            Ok(TaskState::Replaced) | Err(_) => continue,
        }
        counts.total += n;
    }
    counts
}

/// The Tasks page now, its first page of tasks.
///
/// # Errors
/// The store failed.
pub async fn tasks_page(st: &PanelState, project: &str) -> Result<TasksPage, StoreError> {
    tasks_page_at(st, project, TaskPage::default()).await
}

/// The Tasks page now, with the tasks of `page`. The counts are the whole run's. Replaced tasks
/// left the graph: they are not listed.
///
/// # Errors
/// The store failed.
pub async fn tasks_page_at(st: &PanelState, project: &str, page: TaskPage) -> Result<TasksPage, StoreError> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Ok(TasksPage::default()) };
    let list = TaskList::read(&ctx, page).await?;
    tasks_page_of(st, project, &ctx, &list).await
}

/// The Tasks page now, of tasks already read.
pub(in crate::run::api) async fn tasks_page_of(
    st: &PanelState,
    project: &str,
    ctx: &RunCtx,
    list: &TaskList,
) -> Result<TasksPage, StoreError> {
    let counts = task_counts(ctx.store.task_counts(ctx.run_id).await?);
    let gate_rows = ctx.store.gate_rows(ctx.run_id, GATE_ROWS).await?;
    let line = ctx.store.gate_queue(ctx.run_id).await?;
    let (merged_today, sent_back_today) = ctx.store.gate_counts(ctx.run_id, day_start(now_ms())).await?;
    // The gate's last rows can name a task that was not read above: a replaced one, say.
    let mut others = Vec::new();
    for g in gate_rows.iter().filter(|g| !list.unblocks.contains_key(&g.task_id)) {
        others.extend(ctx.store.task(&g.task_id).await?);
    }
    let titles: HashMap<&str, &str> =
        list.open.iter().chain(&list.merged).chain(&others).map(|t| (t.id.as_str(), t.title.as_str())).collect();
    let columns = gate_columns(ctx);
    let rows = gate_rows.iter().map(|g| gate_row(g, &columns, &titles, &line)).collect();
    Ok(TasksPage {
        counts,
        tasks: list.listed().into_iter().map(|t| list.row(t)).collect(),
        queue: pools(st, project),
        rate: None,
        gate: GateView { columns, rows, merged_today, sent_back_today },
    })
}

/// One task's detail now; `None` if the run has no such task, or it was replaced (it left the
/// graph; its history stays in the events).
///
/// # Errors
/// The store failed.
pub async fn task_detail(st: &PanelState, project: &str, id: &str) -> Result<Option<TaskDetail>, StoreError> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Ok(None) };
    // The open tasks are enough: they are the ones that can wait on it.
    let list = TaskList::read(&ctx, TaskPage { offset: 0, limit: Some(0) }).await?;
    task_detail_of(&ctx, &list, id).await
}

/// One task's detail now, its place in the graph from tasks already read.
pub(in crate::run::api) async fn task_detail_of(
    ctx: &RunCtx,
    list: &TaskList,
    id: &str,
) -> Result<Option<TaskDetail>, StoreError> {
    let Some(t) = ctx.store.task(id).await?.filter(|t| t.run_id == ctx.run_id && t.state != TaskState::Replaced) else {
        return Ok(None);
    };
    let history = ctx
        .store
        .subject_events(id, HISTORY)
        .await?
        .into_iter()
        .map(|e| HistoryLine {
            at: e.at,
            text: if e.detail.is_empty() { e.title } else { format!("{}: {}", e.title, e.detail) },
        })
        .collect();
    let worktree = match (t.data.branch.as_str(), &t.data.worker) {
        ("", _) => String::new(),
        (branch, Some(worker)) => format!("{branch} on {worker}"),
        (branch, None) => branch.to_owned(),
    };
    let helpers: Vec<HelperRef> = ctx
        .store
        .children(ctx.run_id, id)
        .await?
        .into_iter()
        .filter(|c| c.state != TaskState::Replaced)
        .map(|c| HelperRef { id: c.id, title: c.title, state: c.state })
        .collect();
    Ok(Some(TaskDetail {
        row: list.row(&t),
        description: t.data.description.clone(),
        contract: t.data.contract.clone(),
        done_test: t.data.done_test.clone(),
        files: t.data.files.clone(),
        lease_mode: t.data.lease_mode,
        reads: t.data.reads.clone(),
        exclusive: t.data.exclusive.clone(),
        actual_files: t.data.actual_files.clone(),
        lease_rev: t.data.lease_rev,
        base_sha: t.data.base_sha.clone(),
        worktree,
        history,
        result: status_block(t.data.result.as_ref()),
        tests: t.data.tests,
        preflight: t.data.preflight.clone(),
        parent: t.data.parent.clone().unwrap_or_default(),
        helpers,
    }))
}

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tests;
