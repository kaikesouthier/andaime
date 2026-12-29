//! What an amendment changes in a task's text, its lease and its counters. Nothing is written here.

use super::{AmendProblem, Packet, TaskAmend};
use crate::lease::valid_entry;

impl Packet {
    /// Takes over the texts, the done-test and the lease fields, if each of them may be so.
    pub(super) fn change(&mut self, amend: &TaskAmend) -> Result<(), AmendProblem> {
        if let Some(title) = &amend.title {
            self.title = one_line(title)?;
        }
        if let Some(description) = &amend.description {
            self.data.description.clone_from(description);
        }
        if let Some(contract) = &amend.contract {
            self.data.contract.clone_from(contract);
        }
        if let Some(done_test) = &amend.done_test {
            let done_test = done_test.trim();
            if self.kind == "build" && done_test.is_empty() {
                return Err(AmendProblem::Invalid("a build task needs a non-empty `done_test`".into()));
            }
            self.data.done_test = done_test.to_owned();
        }
        self.change_lease(amend)?;
        amend.priority.as_deref().map_or(Ok(()), known_priority)
    }

    fn change_lease(&mut self, amend: &TaskAmend) -> Result<(), AmendProblem> {
        if let Some(files) = &amend.files {
            self.may_have_files(files)?;
            self.data.files.clone_from(files);
        }
        if let Some(reads) = &amend.reads {
            valid_entries("reads", reads)?;
            self.data.reads.clone_from(reads);
        }
        if let Some(exclusive) = &amend.exclusive {
            valid_entries("exclusive", exclusive)?;
            self.data.exclusive.clone_from(exclusive);
        }
        Ok(())
    }

    fn may_have_files(&self, files: &[String]) -> Result<(), AmendProblem> {
        if self.kind != "research" && files.is_empty() {
            return Err(AmendProblem::Invalid(
                "a build task needs `files`, the globs of the files it may change".into(),
            ));
        }
        for entry in files {
            if entry.trim().starts_with("resource:") {
                return Err(AmendProblem::Invalid(format!(
                    "`files` names paths; put shared resources in `exclusive` ({entry:?})"
                )));
            }
            valid_entry("files", entry).map_err(AmendProblem::Invalid)?;
        }
        Ok(())
    }

    /// Counts a new lease and takes back what was held against the task, as far as `amend` asks.
    pub(super) fn reset(&mut self, amend: &TaskAmend) {
        let data = &mut self.data;
        if amend.files.is_some() || amend.reads.is_some() || amend.exclusive.is_some() {
            data.lease_rev = data.lease_rev.saturating_add(1);
        }
        data.repair_pending = false;
        if amend.reset_send_backs || amend.requeue {
            data.send_backs = 0;
            data.conflict_send_backs = 0;
        }
        if amend.clear_failure || amend.requeue {
            data.last_failure = None;
            data.paused_at = None;
            data.recovery_escalated = false;
        }
    }
}

fn one_line(title: &str) -> Result<String, AmendProblem> {
    let title = title.trim();
    if title.is_empty() {
        return Err(AmendProblem::Invalid("`title` is empty".into()));
    }
    if title.chars().any(char::is_control) {
        return Err(AmendProblem::Invalid(
            "`title` must be one line, without line breaks or control characters".into(),
        ));
    }
    Ok(title.to_owned())
}

fn valid_entries(field: &str, entries: &[String]) -> Result<(), AmendProblem> {
    for entry in entries {
        valid_entry(field, entry).map_err(AmendProblem::Invalid)?;
    }
    Ok(())
}

fn known_priority(priority: &str) -> Result<(), AmendProblem> {
    if matches!(priority, "path" | "normal" | "improve") {
        return Ok(());
    }
    Err(AmendProblem::Invalid(format!("`priority` must be one of path, normal, improve, not {priority:?}")))
}
