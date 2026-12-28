//! What passed its checks and waits to land hears of a conflict with main as soon as there is one.
//!
//! The landing lane merges a change when its turn comes, and in a busy gate that is hours later. Seen live:
//! of 64 conflicts in a day 35 were told after more than twenty minutes and 24 after more than two hours,
//! and all that time their agents could have resolved them. Git finds out in the controller's own
//! repository, without a worker, and only where main changed a file that the change has too.
//!
//! Each task hears it once this way: main goes on while its agent merges, and in a file that everybody
//! changes it would be sent back again and again before its turn. JSON is left to the lane, for a worker
//! merges by key what git cannot.

use crate::git::GitError;
use crate::run::RunCtx;
use andaime_store::{GateAttemptRow, TaskRow};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

/// What is known of the attempts that wait to land.
#[derive(Default)]
pub(super) struct Clashes {
    known: HashMap<i64, Known>,
}

/// What an attempt changes, and the last main that it was seen to merge with.
struct Known {
    main: String,
    files: HashSet<String>,
}

impl Clashes {
    /// Forgets all attempts that are not `there` any more.
    pub(super) fn keep(&mut self, there: impl Fn(&i64) -> bool) {
        self.known.retain(|id, _| there(id));
    }

    /// The files in which `attempt` conflicts with `main`. None where it merges, or where the lane has to
    /// find out. It is asked at every look at the lane, and git only once for each main.
    pub(super) async fn with_main(
        &mut self,
        ctx: &RunCtx,
        (attempt, task): (&GateAttemptRow, &TaskRow),
        main: &str,
    ) -> Vec<String> {
        if task.data.conflict_send_backs > 0 {
            return Vec::new();
        }
        match self.look(ctx, attempt, main).await {
            Ok(files) => files,
            Err(e) => {
                tracing::debug!(task = %task.id, error = %e, "whether it merges with main shows when its turn comes");
                Vec::new()
            }
        }
    }

    async fn look(&mut self, ctx: &RunCtx, attempt: &GateAttemptRow, main: &str) -> Result<Vec<String>, GitError> {
        let (repos, project) = (&ctx.repos, &ctx.settings.project);
        let (Some(base), Some(head)) = (attempt.base_sha.as_deref(), attempt.task_head_sha.as_deref()) else {
            return Ok(Vec::new());
        };
        let known = match self.known.entry(attempt.id) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let files = repos.changed_files(project, base, head).await?.into_iter().collect();
                new.insert(Known { main: base.to_owned(), files })
            }
        };
        if known.main == main {
            return Ok(Vec::new());
        }
        // First of all: what fails is not asked again on this main.
        let before = std::mem::replace(&mut known.main, main.to_owned());
        if !repos.changed_files(project, &before, main).await?.iter().any(|file| known.files.contains(file)) {
            return Ok(Vec::new());
        }
        let mut files = repos.conflicts(project, main, head).await?;
        files.retain(|file| !file.ends_with(".json"));
        Ok(files)
    }
}
