//! Saving work and bringing branches together: `commit`, `sync`, `merge` and `diff`.

use super::git::{Checkout, Git};
use super::git_dir::link_git_dir;
use super::json::Merged;
use super::left_out;
use super::shape::{check_branch, check_commit};
use super::stream::{Read, cut};
use serde_json::{Value, json};

/// The patch a `diff` returns when the call sets no size.
const DEFAULT_DIFF_BYTES: usize = 32 * 1024;
/// The largest patch a `diff` returns: its answer must stay within the worker's output limit
/// (64 KiB), escaping included.
const MAX_DIFF_BYTES: usize = 40 * 1024;
/// The largest `diff` answer, as JSON.
const MAX_DIFF_ANSWER: usize = 60 * 1024;

/// The file names git printed with `-z`: as they are. Without it a name with an accent or a quote
/// in it comes quoted, which is the name of no file.
pub(super) fn names(listed: &str) -> Vec<String> {
    listed.split('\0').filter(|name| !name.is_empty()).map(str::to_owned).collect()
}

/// `git diff <how> <base> <head>`, plain: no colors, external diff tools or text conversions. What the machine laid for
/// an agent is no part of a change: where main has it still, every branch would seem to delete it.
fn diff_args<'s>(how: &'s str, base: &'s str, head: &'s str) -> [&'s str; 9] {
    ["diff", how, "--no-color", "--no-ext-diff", "--no-textconv", base, head, "--", left_out::NOT_OWN]
}

/// How many changed files an answer names.
pub(super) const CHANGED_SHOWN: usize = 20;

impl<'a> Git<'a> {
    pub(super) async fn commit(&self, rel: &str, branch: &str, message: &str, author: &str) -> Result<Value, String> {
        check_branch(branch)?;
        if branch == "main" {
            return Err("work is never committed to main".into());
        }
        let co = self.checkout_at(rel, false).await?;
        let current = self.ok(&co, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await?;
        if current.trim() != branch {
            return Err(format!("the checkout is on `{}`, not `{branch}`", current.trim()));
        }
        let open = self.conflicts(&co).await?;
        let left_out = self.leave_out(&co).await?;
        self.ok(&co, &left_out.add().iter().map(String::as_str).collect::<Vec<_>>()).await?;
        // Conflict markers only: whitespace errors are not reported unless the files' own
        // attributes ask for them.
        let check = self
            .run(
                &co,
                &["-c", "core.whitespace=-blank-at-eol,-blank-at-eof,-space-before-tab", "diff", "--cached", "--check"],
                "",
            )
            .await?;
        let markers: Vec<&str> =
            check.stdout.lines().filter(|l| l.contains("conflict marker")).map(str::trim).collect();
        if !markers.is_empty() {
            self.reopen(&co, &open).await?;
            return Err(format!("conflict markers are still in the files:\n{}", markers.join("\n")));
        }
        let staged = !self.run(&co, &["diff", "--cached", "--quiet"], "").await?.ok;
        let merging = co.git.join("MERGE_HEAD").exists();
        if staged || merging {
            let message = if message.trim().is_empty() { "Work in progress" } else { message };
            self.run(&co, &["commit", "--quiet", "--no-verify", "-m", message], author).await?.into_result("commit")?;
        }
        let push_spec = format!("HEAD:refs/heads/{branch}");
        let mut merged_remote = false;
        let push = self.run(&co, &["push", "--quiet", "origin", &push_spec], "").await?;
        if !push.ok {
            let failed = format!("git push failed: {}", push.stderr.trim());
            let lower = failed.to_ascii_lowercase();
            if !(lower.contains("non-fast-forward") || lower.contains("fetch first") || lower.contains("rejected")) {
                return Err(failed);
            }
            // Another session or worker moved the task branch on. Bring the pushed tip into this
            // checkout and push the merge; conflicts are left in place for the agent to resolve.
            self.fetch(&co).await?;
            let theirs = format!("origin/{branch}");
            if !self.has_ref(&co, &format!("refs/remotes/{theirs}")).await? {
                return Err(failed);
            }
            match self.merge_with(&co, &["--no-edit", "--no-verify", &theirs]).await? {
                Merged::Done => {}
                Merged::Failed(why) => return Err(format!("{failed}; merging `{theirs}` failed: {why}")),
                Merged::Conflicts(conflicts) => {
                    return Err(format!(
                        "the task branch `{branch}` moved on: merging `{theirs}` left conflicts in: {}. Resolve every \
                         conflict marker, then finish again.",
                        conflicts.join(", ")
                    ));
                }
            }
            merged_remote = true;
            self.ok(&co, &["push", "--quiet", "origin", &push_spec]).await?;
        }
        let listed = self.ok(&co, &["diff", "--name-only", "-z", "--no-renames", "origin/main...HEAD"]).await;
        let files = names(&listed.unwrap_or_default());
        let info = self.head_info(&co).await?;
        Ok(json!({
            "commit": info.head, "committed": staged || merging || merged_remote, "merged_remote": merged_remote,
            "files": files, "left_out": left_out.dumps, "tree": info.tree, "clean": info.clean,
            "too_big": left_out.large.iter().map(|file| (file, false)).chain(left_out.built.iter().map(|file| (file, true)))
                .take(CHANGED_SHOWN)
                .map(|((path, bytes), built)| {
                    if built { json!({"path": path, "bytes": bytes, "built": true}) } else { json!({"path": path, "bytes": bytes}) }
                })
                .collect::<Vec<_>>(),
            "too_big_count": left_out.large.len() + left_out.built.len(), "max_file_bytes": left_out::MAX_FILE_BYTES,
        }))
    }

    pub(super) async fn sync(&self, rel: &str, base: &str) -> Result<Value, String> {
        check_branch(base)?;
        let co = self.checkout_at(rel, false).await?;
        self.fetch(&co).await?;
        let theirs = format!("origin/{base}");
        if !self.has_ref(&co, &format!("refs/remotes/{theirs}")).await? {
            let (info, _) = self.work_info(&co).await?;
            return Ok(json!({
                "merged": false, "missing": true, "base": base, "head": info.head, "tree": info.tree,
                "clean": info.clean, "conflicts": [],
            }));
        }
        // Git begins no merge while another one is open. Seen live: agents at the conflicts of one were told after each
        // restart that bringing in their own branch had failed, which had nothing new.
        if co.git.join("MERGE_HEAD").exists() {
            let conflicts = self.conflicts(&co).await?;
            if !conflicts.is_empty() {
                return Ok(json!({"merged": false, "conflicts": conflicts}));
            }
            if self.is_ancestor(&co, &theirs, "HEAD").await? {
                return self.brought_in(&co).await;
            }
        }
        match self.merge_with(&co, &["--no-edit", "--no-verify", &theirs]).await? {
            Merged::Done => self.brought_in(&co).await,
            Merged::Conflicts(conflicts) => Ok(json!({"merged": false, "conflicts": conflicts})),
            Merged::Failed(why) => Err(format!("git merge failed: {why}")),
        }
    }

    /// The answer of a `sync` after which the checkout has all of the other branch.
    async fn brought_in(&self, co: &Checkout) -> Result<Value, String> {
        let (info, _) = self.work_info(co).await?;
        Ok(json!({"merged": true, "head": info.head, "tree": info.tree, "clean": info.clean, "conflicts": []}))
    }

    /// Has Git count the conflicts in `files` as open again, which adding them had settled. The files stay as they are.
    ///
    /// Seen live: an agent's work was to be saved while it was at a conflict. That was refused for the markers, and from
    /// then on every merge failed over one that was open and had no conflicts.
    async fn reopen(&self, co: &Checkout, files: &[String]) -> Result<(), String> {
        if files.is_empty() {
            return Ok(());
        }
        let args: Vec<&str> =
            ["update-index", "--unresolve"].into_iter().chain(files.iter().map(String::as_str)).collect();
        self.ok(co, &args).await.map(drop)
    }

    pub(super) async fn conflicts(&self, co: &Checkout) -> Result<Vec<String>, String> {
        Ok(names(&self.ok(co, &["diff", "--name-only", "-z", "--diff-filter=U"]).await?))
    }

    pub(super) async fn merge(
        &self,
        project: &str,
        rel: &str,
        branch: &str,
        into: &str,
        gate_branch: &str,
        message: &str,
    ) -> Result<Value, String> {
        for b in [branch, into, gate_branch] {
            check_branch(b)?;
        }
        if !gate_branch.starts_with("gate/") {
            return Err("the merged tree is pushed as a gate/ branch".into());
        }
        let co = self.checkout_at(rel, true).await?;
        self.prepare(project, &co).await?;
        // A clean tree of `into`: whatever an earlier gate run left is gone.
        let _ = self.run(&co, &["merge", "--abort"], "").await?;
        let base_ref = format!("origin/{into}");
        self.ok(&co, &["checkout", "--quiet", "--force", "--detach", &base_ref]).await?;
        self.ok(&co, &["reset", "--quiet", "--hard", &base_ref]).await?;
        self.ok(&co, &["clean", "--quiet", "-ffdx"]).await?;
        link_git_dir(&co).await?;
        let base = self.head(&co).await?;
        let theirs = format!("origin/{branch}");
        if !self.has_ref(&co, &theirs).await? {
            return Err(format!("the task branch {branch} is not in the repository"));
        }
        let head = self.ok(&co, &["rev-parse", &format!("{theirs}^{{commit}}")]).await?.trim().to_owned();
        // Already contained in the base (zero commits, or merged earlier): a no-op, not a merge.
        // Nothing is pushed to the gate branch; the controller verifies the ancestry itself.
        if self.run(&co, &["merge-base", "--is-ancestor", &head, &base], "").await?.ok {
            let info = self.head_info(&co).await?;
            return Ok(json!({
                "merged": true, "no_op": true, "base": base, "head": head, "commit": base,
                "tree": info.tree, "clean": info.clean, "conflicts": [],
            }));
        }
        match self.merge_with(&co, &["--no-ff", "--no-verify", "-m", message, &theirs]).await? {
            Merged::Done => {}
            Merged::Conflicts(conflicts) => {
                let _ = self.run(&co, &["merge", "--abort"], "").await?;
                return Ok(json!({"merged": false, "base": base, "head": head, "conflicts": conflicts}));
            }
            Merged::Failed(why) => {
                let _ = self.run(&co, &["merge", "--abort"], "").await?;
                return Err(format!("git merge failed: {why}"));
            }
        }
        // Never report `merged: true` for a non-merge: the commit must be a fresh two-parent
        // merge of base and the task head.
        let listed = self.ok(&co, &["rev-list", "--parents", "-n", "1", "HEAD"]).await?;
        let parts: Vec<&str> = listed.split_whitespace().collect();
        if parts.len() != 3
            || parts.first() == Some(&base.as_str())
            || parts.get(1) != Some(&base.as_str())
            || parts.get(2) != Some(&head.as_str())
        {
            let _ = self.run(&co, &["reset", "--quiet", "--hard", &base], "").await;
            return Err(format!(
                "git merge did not create a two-parent merge commit of {base} and {head}: {}",
                listed.trim()
            ));
        }
        self.ok(&co, &["push", "--quiet", "origin", &format!("HEAD:refs/heads/{gate_branch}")]).await?;
        let info = self.head_info(&co).await?;
        Ok(json!({
            "merged": true, "no_op": false, "base": base, "head": head, "commit": info.head,
            "tree": info.tree, "clean": info.clean, "conflicts": [],
        }))
    }

    pub(super) async fn diff(
        &self,
        rel: &str,
        base: &str,
        head: &str,
        max_bytes: Option<usize>,
    ) -> Result<Value, String> {
        check_commit(base)?;
        check_commit(head)?;
        let co = self.checkout_at(rel, false).await?;
        let max = max_bytes.unwrap_or(DEFAULT_DIFF_BYTES).min(MAX_DIFF_BYTES);
        let listed =
            ["diff", "--name-only", "-z", "--no-ext-diff", "--no-textconv", base, head, "--", left_out::NOT_OWN];
        let listed = self.ok(&co, &listed).await?;
        let files = names(&listed);
        let stat = self.ok(&co, &diff_args("--stat=100", base, head)).await?;
        // A byte more than is kept tells whether the patch was cut; git is stopped once it came.
        let patch = self
            .run_reading(&co, &diff_args("--find-renames", base, head), "", max + 1, Read::Head)
            .await?
            .into_result("diff")?;
        let patch = patch.strip_suffix("\n[cut]").unwrap_or(&patch);
        let mut keep = max;
        loop {
            let shown = cut(patch, keep);
            let answer = json!({
                "files": files,
                "stat": cut(&stat, 4096),
                "patch": shown,
                "truncated": shown.len() < patch.len(),
            });
            // Escaping can grow the answer past the output limit; then keep less of the patch.
            if answer.to_string().len() <= MAX_DIFF_ANSWER || keep == 0 {
                return Ok(answer);
            }
            keep /= 2;
        }
    }
}

#[cfg(test)]
#[path = "merge_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "commit_tests.rs"]
mod commit_tests;
