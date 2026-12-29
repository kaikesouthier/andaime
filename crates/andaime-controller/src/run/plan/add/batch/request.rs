//! What the request that a planner answers lets it add.

use super::Named;
use crate::run::plan::add::PlanAdded;
use crate::run::plan::request::{PlanKind, PlanRequest};

/// Why the request takes no new task at all.
pub(super) fn adds_nothing(request: &PlanRequest) -> Option<String> {
    request.is_unblock().then(|| {
        format!(
            "this is an Unblock request for cluster `{}`: `add_tasks` is not allowed; use `narrow_lease`, \
             `release_lease` or `finish`",
            request.cluster_name().unwrap_or("?")
        )
    })
}

/// The batch replaces other tasks than the request is about.
pub(super) fn wrong_replaces(request: &PlanRequest, replaces: &[String]) -> Vec<String> {
    match &request.kind {
        PlanKind::Split { target } => wrong_split(target, replaces).into_iter().collect(),
        PlanKind::Reissue { targets } => {
            let others = replaces.iter().filter(|old| !targets.contains(old));
            let wrong = |old: &String| {
                format!("this Reissue request targets {}; `replaces` cannot include `{old}`", targets.join(", "))
            };
            others.map(wrong).collect()
        }
        _ if replaces.is_empty() => Vec::new(),
        kind => vec![format!(
            "`replaces` ({}) is only allowed for a Split or Reissue request; this is a {} request: call \
             `add_tasks` without `replaces`",
            replaces.join(", "),
            kind.name()
        )],
    }
}

fn wrong_split(target: &str, replaces: &[String]) -> Option<String> {
    match replaces {
        [] => Some(format!("this Split request replaces `{target}`: pass `replaces` = \"{target}\"")),
        [one] if one == target => None,
        _ => Some(format!(
            "this Split request replaces `{target}`; `replaces` must be `{target}`, not {}",
            replaces.join(", ")
        )),
    }
}

/// The request allows fewer than `tasks` more, after what its session `added`.
pub(super) fn too_many(request: &PlanRequest, tasks: usize, added: &PlanAdded) -> Option<String> {
    let remaining = request.max_tasks.saturating_sub(added.tasks);
    (request.max_tasks > 0 && tasks > remaining).then(|| {
        format!(
            "this {} request allows at most {} task(s) in this session and {} were already added: add \
             at most {remaining} task(s) in this call (or finish without adding tasks)",
            request.kind.name(),
            request.max_tasks,
            added.tasks
        )
    })
}

/// A Fill request is for improvements, and allows only so much else.
pub(super) fn too_urgent(request: &PlanRequest, batch: &[Named], added: &PlanAdded) -> Option<String> {
    if !request.is_fill() || request.max_non_improve == usize::MAX {
        return None;
    }
    let call_non = batch.iter().filter(|one| one.task.priority != "improve").count();
    (added.non_improve.saturating_add(call_non) > request.max_non_improve).then(|| {
        format!(
            "this Fill request allows at most {} non-improve (`path`/`normal`) task(s) and {} were already \
             added; this call has {call_non} non-improve task(s), while every task defaults to `improve`: use \
             `improve` priority or fewer non-improve tasks",
            request.max_non_improve, added.non_improve
        )
    })
}
