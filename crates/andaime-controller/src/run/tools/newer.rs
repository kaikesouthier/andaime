//! A piece of work that was begun before its owner changed something on main, and is given up for it.
//!
//! Seen live: an owner laid a check on main that did not work, and mended it eight minutes later. Whoever had begun
//! in between kept the broken one, could not pass it, and was not allowed to change it. So they said that it cannot
//! be done, which was true of their checkout and of nothing else. A checkout gets the newer main when work comes back
//! from the gate, and this work never went there. Now the machine brings it in before it believes them.
//!
//! Others copied the newer file from main, as they were told, and heard at every `finish` that they had changed it: it
//! was compared with the main they began on. What main has in the same form is no change of theirs ([`Repos::new_to`]).
//!
//! [`Repos::new_to`]: crate::git::Repos::new_to

use super::closing::agent_place;
use super::finish::{FinishError, FinishTool};
use super::text;
use crate::git::{MAIN, full_sha};
use crate::run::host::task_dir;
use crate::run::{Caller, RunCtx, repo};
use andaime_agent::HostResult;
use andaime_store::TaskRow;

impl FinishTool {
    /// What the agent hears that wants to hand `task` back as impossible while main has newer files of the owner's
    /// than its checkout: they are in it now, and it tries again. `None`: it has them all, or they could not be
    /// brought in, and its word counts.
    pub(super) async fn owner_changed(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: &TaskRow,
    ) -> Option<HostResult> {
        Box::pin(self.bring_owners_files(ctx, caller, exec_id, task)).await.unwrap_or_else(|error| {
            tracing::info!(task = %task.id, %error, "could not bring the owner's newer files into a checkout");
            None
        })
    }

    async fn bring_owners_files(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: &TaskRow,
    ) -> Result<Option<HostResult>, FinishError> {
        let unread = |e: crate::git::GitError| FinishError::State(format!("the repository could not be read: {e}"));
        let (project, kept) = (&ctx.settings.project, &ctx.settings.gate.owned);
        let Some(main) = ctx.repos.rev(project, MAIN).await.map_err(unread)? else { return Ok(None) };
        let place = agent_place(ctx, caller).await?;
        let dir = task_dir(&caller.agent, &task.id);
        let status = repo::repo_exec(
            format!("{exec_id}.has"),
            &place.worker,
            repo::checkout_status_input(&dir),
            repo::CHECKOUT_TIMEOUT_SECS,
            &caller.agent,
        );
        let status = self.ask(status, &place, "the look at your checkout").await?;
        let mut head = text(&status, "head").to_owned();
        // Commits of its own that were never pushed: the controller learns of them by a push.
        if !full_sha(&head) || !ctx.repos.has_commit(project, &head).await.map_err(unread)? {
            let commit = repo::commit_exec(
                format!("{exec_id}.has.push"),
                &place.worker,
                &dir,
                &repo::task_branch(task),
                &format!("{}: work so far", task.id),
                &caller.agent,
                &caller.agent,
            );
            text(&self.ask(commit, &place, "commit").await?, "commit").clone_into(&mut head);
        }
        // What main has that this work began without.
        let since = ctx.repos.new_to(project, &head, &main).await.map_err(unread)?;
        let theirs = crate::brief::owners_among(&ctx.store, project, kept, &since).await?;
        if theirs.is_empty() {
            return Ok(None);
        }
        let sync = repo::sync_exec(format!("{exec_id}.newer"), &place.worker, &dir, MAIN, &caller.agent);
        let synced = self.ask(sync, &place, "bringing the latest main into your checkout").await?;
        let conflicts = repo::sync_conflicts(&synced.to_string());
        let open = if conflicts.is_empty() {
            String::new()
        } else {
            format!(" It left conflicts in {}: resolve them first.", conflicts.join(", "))
        };
        tracing::info!(task = %task.id, files = %theirs.join(" "), "the owner's newer files came into a checkout");
        Ok(Some(HostResult::ok(format!(
            "Not handed back yet. The owner changed `{}` on main after you began, and your checkout had the older \
             ones. The latest main is merged into it now.{open} See what is new with `git diff {head} HEAD -- {}`, and \
             try again what failed. Then call `finish`; if it still cannot be done, with `blocked` once more.",
            theirs.join("`, `"),
            theirs.join(" "),
        ))))
    }
}

#[cfg(test)]
mod tests {
    use super::super::closing::tests::World;
    use andaime_store::TaskState;
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn work_that_began_before_the_owner_mended_a_file_gets_it_and_tries_again() {
        let mut w = World::new().await;
        let mut settings = (*w.kit.ctx.settings).clone();
        settings.gate.owned = vec!["ci.sh".into(), "rules/".into()];
        w.kit.ctx.settings = Arc::new(settings);
        let blocked = || json!({"outcome": "blocked", "reason": "ci.sh fails before it comes to my work"});
        let began = w.git.rev("main").unwrap();
        let (id, caller) = w.task("build", "bash ci.sh", &["src/**"], &began).await;

        w.git.land("rules/names.txt", "newer").await;
        let now = w.git.rev("main").unwrap();
        w.link.set("sync", &json!({"merged": true, "head": now, "clean": true, "conflicts": []}));
        w.link.asked();
        let r = w.finish(&caller, "c1", blocked()).await;
        assert!(!r.is_error && !r.end, "{}", r.content);
        assert!(r.content.contains("The owner changed `rules/`") && !r.content.contains("conflicts"), "{}", r.content);
        assert_eq!(w.link.asked(), ["checkout_status", "sync"]);
        assert_eq!(w.row(&id).await.state, TaskState::Running);

        // It has it now, and what others of the team changed since is no reason to wait.
        w.git.land("src/b.rs", "theirs").await;
        w.link.set("checkout_status", &json!({"head": now, "clean": true}));
        let r = w.finish(&caller, "c2", blocked()).await;
        assert!(r.end, "{}", r.content);
        assert_eq!(w.link.asked(), ["checkout_status", "commit"]);
        assert_eq!(w.row(&id).await.state, TaskState::Paused);
    }

    #[tokio::test]
    async fn an_agents_word_counts_where_the_newer_files_cannot_be_brought_in() {
        let mut w = World::new().await;
        let mut settings = (*w.kit.ctx.settings).clone();
        settings.gate.owned = vec!["ci.sh".into()];
        w.kit.ctx.settings = Arc::new(settings);
        let began = w.git.rev("main").unwrap();
        let (id, caller) = w.task("build", "bash ci.sh", &["src/**"], &began).await;
        w.git.land("ci.sh", "newer").await;
        // The worker has no answer for `sync`.
        let r = w.finish(&caller, "c1", json!({"outcome": "blocked", "reason": "x"})).await;
        assert!(r.end, "{}", r.content);
        assert_eq!(w.row(&id).await.state, TaskState::Paused);
    }

    #[tokio::test]
    async fn a_copy_of_the_owners_newer_file_is_no_change_of_it() {
        let mut w = World::new().await;
        let mut settings = (*w.kit.ctx.settings).clone();
        settings.gate.owned = vec!["ci.sh".into()];
        w.kit.ctx.settings = Arc::new(settings);
        let began = w.git.rev("main").unwrap();
        let (id, caller) = w.task("build", "bash ci.sh", &["src/**", "ci.sh"], &began).await;
        w.git.land("ci.sh", "newer").await;
        let hand_in = |ci: &str| {
            let files = [("ci.sh", ci), ("src/new.rs", "y = 2\n")];
            let commit = w.git.commit_all_on(&began, &format!("task/{id}"), &files);
            w.link.set("commit", &json!({"commit": commit, "committed": true, "files": ["ci.sh", "src/new.rs"]}));
        };
        hand_in("made easier");
        let r = w.finish(&caller, "c1", json!({})).await;
        assert!(r.is_error && r.content.contains("`ci.sh`: this belongs to the owner"), "{}", r.content);
        hand_in("newer");
        let r = w.finish(&caller, "c2", json!({})).await;
        assert!(r.end, "{}", r.content);
        assert_eq!(w.row(&id).await.data.actual_files, ["src/new.rs"]);
    }
}
