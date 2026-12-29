//! The files a helper may write: nobody else may hold one of them.

use super::MAX_HELPER_DEPTH;
use super::request::{Other, Parent, Request, refused};
use crate::StoreError;
use crate::lease::{Lease, LeasePolicy, hard_conflict};
use crate::query::query_all;
use crate::tasks::TaskData;
use crate::tasks::add::TaskProblem;
use crate::tasks::halt::Halt;
use crate::tasks::lease::{lease_text, read_lease_row};
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::fmt::Arguments;

/// What the helper would hold.
struct Footprint {
    lease: Lease,
    /// The same as a refusal names it.
    text: String,
}

impl Footprint {
    /// Refuses the helper when `whose` lease, that of a task of `kind` with `data`, overlaps with it.
    fn apart_from(&self, whose: Arguments<'_>, kind: &str, data: &TaskData) -> Result<(), Halt<TaskProblem>> {
        if !hard_conflict(&self.lease, &Lease::of_data(data, kind, LeasePolicy::Legacy)) {
            return Ok(());
        }
        let (own, theirs) = (&self.text, lease_text(kind, data));
        Err(refused(format!("the helper's files ({own}) overlap {whose}'s lease ({theirs})")))
    }
}

impl Request {
    /// The helper's lease must be disjoint from the ancestor chain's, from its open siblings' and from
    /// that of every other open task. A research child with no files/exclusive declares no lease; a
    /// non-research empty `files` is `Any` and overlaps every non-read-only child (P0-01). W1's
    /// `exclusive` scopes join the footprint on both sides.
    pub(super) fn files_are_free(
        &self,
        c: &Connection,
        parent: &Parent,
        children: &[Other],
    ) -> Result<(), Halt<TaskProblem>> {
        let lease = Lease::of_data(&self.task.data, &self.task.kind, LeasePolicy::Legacy);
        if lease.read_only {
            return Ok(());
        }
        let own = Footprint { lease, text: lease_text(&self.task.kind, &self.task.data) };
        let mut checked = self.apart_from_ancestors(c, parent, &own)?;
        for child in children.iter().filter(|child| child.state.is_open()) {
            own.apart_from(format_args!("open helper {}", child.id), &child.kind, &child.data()?)?;
        }
        checked.extend(children.iter().map(|child| child.id.clone()));
        self.apart_from_the_rest(c, &own, &checked)
    }

    /// Goes up from the parent. Returns the ids of the tasks it came by.
    fn apart_from_ancestors(
        &self,
        c: &Connection,
        parent: &Parent,
        own: &Footprint,
    ) -> Result<HashSet<String>, Halt<TaskProblem>> {
        let mut seen: HashSet<String> = HashSet::from([parent.id.clone()]);
        own.apart_from(format_args!("{}", parent.id), &parent.kind, &parent.data)?;
        let mut above = parent.data.parent.clone();
        let mut hops = 1u8;
        while let Some(id) = above {
            if !seen.insert(id.clone()) || hops > MAX_HELPER_DEPTH.saturating_add(1) {
                break;
            }
            hops = hops.saturating_add(1);
            let Some((kind, data)) = self.of_this_run(c, &id)? else { break };
            own.apart_from(format_args!("ancestor {id}"), &kind, &data)?;
            above = data.parent;
        }
        Ok(seen)
    }

    /// The kind and the data of the task `id`, if the run has it.
    fn of_this_run(&self, c: &Connection, id: &str) -> Result<Option<(String, TaskData)>, StoreError> {
        match read_lease_row(c, id)? {
            Some((kind, run, _, raw)) if run == self.run_id => {
                let data = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                Ok(Some((kind, data)))
            }
            _ => Ok(None),
        }
    }

    /// No other open non-read-only task of the run may hold a lease the helper's hard footprint
    /// conflicts with: a helper must never start already lease-blocked by another open task (for
    /// example two parents whose helpers cross leases).
    fn apart_from_the_rest(
        &self,
        c: &Connection,
        own: &Footprint,
        checked: &HashSet<String>,
    ) -> Result<(), Halt<TaskProblem>> {
        let others: Vec<Other> = query_all(
            c,
            "SELECT id, state, kind, data FROM tasks
             WHERE run_id = ?1 AND state NOT IN ('merged', 'replaced')
               AND id <> ?2 AND json_valid(data)
             ORDER BY seq",
            params![self.run_id, self.parent],
            Other::from_row,
            ("prepare open tasks for a helper lease check", "list open tasks"),
        )?;
        for other in others.iter().filter(|other| !checked.contains(&other.id)) {
            own.apart_from(format_args!("open task {} ({})", other.id, other.state), &other.kind, &other.data()?)?;
        }
        Ok(())
    }
}
