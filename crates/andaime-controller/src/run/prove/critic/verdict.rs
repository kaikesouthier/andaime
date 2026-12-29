//! What becomes of a verdict: it is remembered, the owner hears what is good, and what is not becomes a task.

use super::look::Look;
use super::of::Of;
use super::{CANNOT_SEE, Critic, FOR_LOOKS, NAMED, Said};
use crate::run::Cluster;
use crate::run::gate::GateError;
use crate::run::prove::add_task;
use andaime_agent::Role;
use andaime_store::{Level, NewEvent, NewTask, StoreError, TaskData};

impl Critic {
    /// Notes what was said, and has it mended.
    pub(super) async fn take(&self, look: &Look, said: Said) -> Result<(), GateError> {
        let mut memory = self.memory().await?;
        memory.going = self.looks.len();
        let mut judged = memory.parts.get(&look.of.name()).cloned().unwrap_or_default();
        match said {
            Said::Later => return Ok(self.keep(&memory).await?),
            Said::Nothing => judged.fails += 1,
            Said::Down(why) => {
                judged.fails += 1;
                self.down(&look.of, (judged.fails, &why), &mut memory).await?;
            }
            Said::Again(seen) => {
                self.tried_again(look, &mut judged, seen).await?;
                memory.parts.insert(look.of.name(), judged);
                return Ok(self.keep(&memory).await?);
            }
            Said::Used(found) => {
                judged.used(&found, look.of.quiet());
                if !found.probes.is_empty() {
                    if let Some(task) = self.ask(look, look.of.shown(&found.probes, None)).await? {
                        judged.over = false;
                        judged.rounds += 1;
                        (judged.quiet, judged.back) = (0, 0);
                        judged.task = task;
                        judged.name(found.probes.iter().map(|p| p.says.clone()).collect());
                        judged.probes = found.probes;
                    } else {
                        judged.fails += 1;
                    }
                } else if judged.over {
                    self.tell(&look.of).await;
                }
            }
            Said::Faults(says) if says.is_empty() => {
                judged.over = true;
                self.tell(&look.of).await;
            }
            Said::Faults(says) if says.iter().all(|s| unseen(s)) => {
                tracing::info!(page = %look.of.name(), "the critic does not get to see a page");
                judged.fails += 1;
            }
            Said::Faults(says) => {
                let says: Vec<String> = says.into_iter().filter(|s| !unseen(s)).take(NAMED).collect();
                if let Some(task) = self.ask(look, look.of.told(&says)).await? {
                    judged.over = false;
                    judged.rounds += 1;
                    judged.fails = 0;
                    judged.task = task;
                    judged.name(says);
                } else {
                    judged.fails += 1;
                }
            }
        }
        judged.main.clone_from(&look.main);
        if matches!(look.of, Of::Part(_)) {
            judged.judged_by(self.ctx.store.files_read(&look.ids).await?);
        }
        memory.parts.insert(look.of.name(), judged);
        Ok(self.keep(&memory).await?)
    }

    async fn tell(&self, of: &Of) {
        self.say(Level::Info, of.good()).await;
    }

    pub(super) async fn say(&self, level: Level, (title, detail): (String, String)) {
        let event = NewEvent {
            level,
            kind: "pages",
            subject: self.ctx.settings.project.clone(),
            title,
            detail,
            link: "overview",
        };
        if let Err(error) = self.ctx.store.add_event(event).await {
            tracing::warn!(%error, "could not say what came of a part");
        }
    }

    /// Adds the task that mends what was found, with `description`; none if it could not be added.
    pub(super) async fn ask(&self, look: &Look, description: String) -> Result<Option<String>, StoreError> {
        let files = match look.of {
            Of::Page(_) => self.ctx.settings.pages.patterns().to_vec(),
            Of::Part(_) => Vec::new(),
        };
        self.add(look.of.title(), look.of.priority(), files, description).await
    }

    /// Adds a task for a builder; none if it could not be added.
    pub(super) async fn add(
        &self,
        title: String,
        priority: &str,
        files: Vec<String>,
        description: String,
    ) -> Result<Option<String>, StoreError> {
        let ctx = &self.ctx;
        let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
        let Some(cluster) = ctx.settings.clusters.iter().find(builds) else { return Ok(None) };
        let task = NewTask {
            key: "critic".into(),
            cluster: cluster.id.clone(),
            title: title.clone(),
            kind: "build".into(),
            priority: priority.into(),
            deps: Vec::new(),
            data: TaskData {
                description,
                files,
                lease_mode: ctx.settings.lease_policy.mode(),
                created_by: FOR_LOOKS.into(),
                ..TaskData::default()
            },
        };
        if !add_task(ctx, task).await? {
            return Ok(None);
        }
        let open = ctx.store.open_tasks(ctx.run_id).await?;
        Ok(open.into_iter().rfind(|t| t.title == title).map(|t| t.id))
    }
}

fn unseen(says: &str) -> bool {
    says.trim_start_matches(['*', '`', '"', ' ']).to_lowercase().starts_with(CANNOT_SEE)
}
