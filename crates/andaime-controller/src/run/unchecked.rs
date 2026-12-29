//! A project whose check checks nothing: a new project is set up with a check that runs `ci.sh` once there is one,
//! and passes until then. Whoever plans the beginning is to have it written. Seen live: in two of four projects
//! nobody had, and more than 800 pieces landed without anything being tried. So the machine has it written.

use super::pace::PLACES;
use super::prove::add_task;
use super::{Cluster, RunCtx};
use crate::config::{CI, CI_COMMAND};
use crate::git::{GitError, MAIN};
use andaime_agent::Role;
use andaime_store::{NewTask, StoreError, TaskData, TaskState};

/// So many pieces have landed before it asks: the first ones may bring it.
const LANDED: usize = 12;
/// So often it is asked for. A project that never gets one by then has a reason that nobody here can see.
const TELLS: usize = 3;
const FOR_CHECK: &str = "unchecked";

/// Has a check written, if the project builds something and has none.
pub(super) async fn go(ctx: &RunCtx) -> Result<(), StoreError> {
    let bare = ctx.settings.checks.iter().any(|check| check.command.trim() == CI_COMMAND);
    let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
    let Some(cluster) = ctx.settings.clusters.iter().find(builds).filter(|_| bare && !ctx.settings.only_reads()) else {
        return Ok(());
    };
    if has_one(ctx).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "could not see whether the project has a check of its own");
        true
    }) {
        return Ok(());
    }
    let tasks = ctx.store.tasks(ctx.run_id).await?;
    let (landed, asked): (Vec<_>, Vec<_>) = (
        tasks.iter().filter(|t| t.state == TaskState::Merged && t.kind != "research").collect(),
        tasks.iter().filter(|t| t.data.created_by == FOR_CHECK).collect(),
    );
    if landed.len() < LANDED || asked.len() >= TELLS || asked.iter().any(|t| t.state.is_open()) {
        return Ok(());
    }
    let task = NewTask {
        key: FOR_CHECK.into(),
        cluster: cluster.id.clone(),
        title: format!("Give the project a check of its own: `{CI}`"),
        kind: "build".into(),
        priority: "high".into(),
        deps: Vec::new(),
        data: TaskData {
            description: told(landed.len()),
            files: PLACES.map(str::to_owned).to_vec(),
            done_test: format!("test -f {CI} && sh ./{CI}"),
            lease_mode: ctx.settings.lease_policy.mode(),
            created_by: FOR_CHECK.into(),
            ..TaskData::default()
        },
    };
    add_task(ctx, task).await?;
    Ok(())
}

async fn has_one(ctx: &RunCtx) -> Result<bool, GitError> {
    let project = &ctx.settings.project;
    let Some(main) = ctx.repos.rev(project, MAIN).await? else { return Ok(true) };
    Ok(!ctx.repos.present(project, &main, &[CI.to_owned()]).await?.is_empty())
}

fn told(landed: usize) -> String {
    format!(
        "Whatever lands in this project is checked with `{CI}` first, and there is none: {landed} pieces have landed \
         and nothing was tried before any of them. Write it, at the top of the repository.\n\n\
         1. **What it runs.** That every file is sound (it compiles, its types fit, the project's own rules for style \
         hold), and the tests that are quick and say the same each time. Use what the project has; bring no new tool \
         where one is there. It needs no network and no key.\n\
         2. **How long.** Under 3 minutes. Run parts that do not touch each other side by side, each with a folder and \
         ports of its own. Print one line for each part with its seconds.\n\
         3. **When it fails.** It ends with another number than 0 if any part failed, and with 0 only if all of them \
         ran. At the end stands which part failed, and the last lines it wrote. A part that fails must not hide what \
         the others say.\n\
         4. **Tests that fail on main today** stay out, by name, in a list with one line each on what is wrong. Do not \
         mend them here, and change no test so that it fits. Name them in your report under `next`.\n\
         5. **What somebody can run alone.** `sh ./{CI} <part>` runs that part only.\n\n\
         Whether the goals of the project are met is tried elsewhere: leave that out.\n\n\
         It is done when it passes three times in a row on main as it is, and when it fails, with the right line at \
         its end, after you broke one file and one test on purpose. Put both back.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::plan::testkit::Kit;
    use crate::run::tools::testgit::TestGit;
    use crate::run::{Check, RunSettings};
    use andaime_store::TaskRow;
    use std::sync::Arc;

    async fn kit(command: &str) -> (Kit, TestGit) {
        let mut kit = Kit::new().await;
        let checks = vec![Check { name: "ci".into(), command: command.into(), ..Check::default() }];
        kit.ctx.settings = Arc::new(RunSettings { checks, ..(*kit.ctx.settings).clone() });
        let git = TestGit::new(&kit).await;
        for n in 0..LANDED {
            let id = kit.add_task(&format!("Piece {n}")).await;
            kit.ctx.store.set_task_state(&id, TaskState::Merged, None).await.unwrap();
        }
        (kit, git)
    }

    async fn asked(kit: &Kit) -> Vec<TaskRow> {
        go(&kit.ctx).await.unwrap();
        let mut tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        tasks.retain(|t| t.data.created_by == FOR_CHECK);
        tasks
    }

    #[tokio::test]
    async fn a_project_without_a_check_of_its_own_gets_one_task_for_it() {
        let (kit, git) = kit(CI_COMMAND).await;
        let first = asked(&kit).await;
        assert_eq!((first.len(), first[0].data.done_test.as_str()), (1, "test -f ci.sh && sh ./ci.sh"));
        assert!(first[0].data.description.contains("12 pieces have landed"), "{}", first[0].data.description);
        assert_eq!(asked(&kit).await.len(), 1, "one at a time");
        kit.ctx.store.set_task_state(&first[0].id, TaskState::Merged, None).await.unwrap();
        assert_eq!(asked(&kit).await.len(), 2, "it landed and there is still none");
        let second = asked(&kit).await.pop().unwrap();
        kit.ctx.store.set_task_state(&second.id, TaskState::Merged, None).await.unwrap();
        git.land("ci.sh", "true\n").await;
        assert_eq!(asked(&kit).await.len(), 2, "now there is one");
    }

    #[tokio::test]
    async fn a_check_the_owner_wrote_is_left_alone() {
        let (kit, _git) = kit("make test").await;
        assert!(asked(&kit).await.is_empty());
    }
}
