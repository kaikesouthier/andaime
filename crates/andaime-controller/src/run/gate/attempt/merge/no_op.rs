//! A merge that had nothing to do, for the base has the task's work already.

use super::{Answer, CheckedMerge, Refused, invalid};

impl Answer<'_> {
    /// Accepts a no-op: the merged head is in the base, and the task branch still points at it.
    pub(super) async fn no_op(self) -> Result<CheckedMerge, Refused> {
        let Self { ctx, expect, base, commit, .. } = &self;
        let (repos, project) = (&ctx.repos, &ctx.settings.project);
        if self.says_no_op && commit != base {
            return invalid(format!(
                "the merge reported a no-op but answered commit {commit} instead of its base {base}"
            ));
        }
        let head = self.no_op_head()?;
        if let Some(want) = expect.head.filter(|want| head != *want) {
            let what = format!("the merge reported a no-op at {head}, not the recorded head {want}");
            return Err(self.not_as_recorded(want, what));
        }
        if !repos.has_commit(project, &head).await? {
            return invalid(format!(
                "the merge reported a no-op with head {head}, which is not a commit in the repository"
            ));
        }
        // The no-op is only sound while the branch still points at that head: a later commit
        // would otherwise be dropped when the attempt marks the task merged.
        self.branch_still_at(&head)?;
        if expect.base.is_none() && !self.base_on_main {
            return invalid(format!(
                "the merge answered base {base}, which is not on main's history (its parents are {base})"
            ));
        }
        if !repos.is_ancestor(project, &head, base).await? {
            return invalid(format!("the merge reported a no-op, but {head} is not contained in {base}"));
        }
        let tree = repos.tree(project, base).await?;
        Ok(CheckedMerge { commit: base.clone(), base: self.base, head, tree, no_op: true })
    }

    /// The merged task head: from the worker when it says, else the recorded head, else the
    /// head read before the merge call (an older worker's no-op answer is only `commit == base`).
    fn no_op_head(&self) -> Result<String, Refused> {
        let expected = self.expect.head.or(self.expect.branch_before).map(str::to_owned);
        self.head.clone().or(expected).ok_or_else(|| {
            Refused::Invalid(format!(
                "the merge reported a no-op for {} without the task head of {}",
                self.base, self.expect.branch
            ))
        })
    }
}
