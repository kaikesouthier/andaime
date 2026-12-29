//! The tasks of the first wave: how each is handed out, and what becomes of it. Those that write the
//! documents and the parts of the plan are looked at here.

use super::state::{Doc, State, Wave};
use super::{LINE_CHARS, clusters, parts, told};
use crate::run::prove::added;
use crate::run::prove::round::Prover;
use crate::run::prove::write::{give_up, staffed, why};
use andaime_store::{FOR_PLAN, NewTask, StoreError, TaskData, TaskRow, TaskState};

/// So many questions that the plan left open are looked into at once. The plan holds without the answers,
/// and all agents share the turns the models have: thirty of them made every builder wait.
pub(super) const BESIDE_BUILDING: usize = 4;

impl Prover {
    /// Looks at the tasks of the documents from the one at `from` on. Returns how many documents there are.
    pub(super) async fn see_to_docs(
        &self,
        wave: &mut Wave,
        from: usize,
        tasks: &[TaskRow],
    ) -> Result<usize, StoreError> {
        for n in from..wave.docs.len() {
            let Some(mut doc) = wave.docs.get(n).cloned() else { break };
            let late = wave.plan.task.is_some() || wave.there || wave.is_past(&doc);
            let on = |d: &&Doc| d.task.is_some() && d.state == State::Open;
            if wave.there && doc.task.is_none() && wave.docs.iter().filter(on).count() >= BESIDE_BUILDING {
                continue; // it waits for one of those
            }
            let files = vec![doc.file.clone(), parts::beside(&doc.file)];
            // Once there is a plan, whoever builds by it goes first.
            let priority = if wave.there { "normal" } else { "path" };
            if self.see_to_paper(&mut doc, (files, priority), tasks).await? && late {
                wave.late.push(doc.file.clone());
            }
            if let Some(there) = wave.docs.get_mut(n) {
                *there = doc;
            }
        }
        Ok(wave.docs.len())
    }

    /// Begins the parts of the plan whose documents are there, and looks at their tasks.
    pub(super) async fn see_to_parts(&self, wave: &mut Wave, tasks: &[TaskRow]) -> Result<(), StoreError> {
        if let Some((_, cluster)) = clusters(&self.ctx) {
            wave.begin_parts(&cluster);
        }
        for part in &mut wave.parts {
            let files = part.files();
            self.see_to_paper(&mut part.doc, (files, "path"), tasks).await?;
        }
        Ok(())
    }

    /// Looks at the task that writes `doc` and may change `files`, and gives it to the next agent when it
    /// ended without. Returns whether the document came to main just now.
    async fn see_to_paper(
        &self,
        doc: &mut Doc,
        (files, priority): (Vec<String>, &str),
        tasks: &[TaskRow],
    ) -> Result<bool, StoreError> {
        if !matches!(doc.state, State::Open | State::Written) {
            return Ok(false);
        }
        let Some(task) = found(doc.task.as_deref(), &doc.file, tasks) else {
            // It was not handed out yet, or in a run that is over.
            (doc.task, doc.state) = (None, State::Open);
            doc.task =
                self.hand_out(doc.title.clone(), doc.cluster.clone(), doc.asks.clone(), (files, priority)).await?;
            return Ok(false);
        };
        doc.task = Some(task.id.clone());
        match task.state {
            TaskState::Merged => {
                doc.state = State::There;
                return Ok(true);
            }
            TaskState::Gate => doc.state = State::Written,
            TaskState::Paused => {
                let reason = why(task);
                give_up(&self.ctx, task, &reason).await?;
                doc.ended_without(told::cut(reason.trim(), LINE_CHARS));
            }
            TaskState::Replaced => {
                if let Some(next) = task.data.replaced_by.first() {
                    doc.task = Some(next.clone());
                } else {
                    (doc.state, doc.why) = (State::Out, why(task));
                }
            }
            _ => doc.state = State::Open,
        }
        Ok(false)
    }

    /// Adds a task of the wave that writes `files`. Returns its id.
    pub(super) async fn hand_out(
        &self,
        title: String,
        cluster: String,
        description: String,
        (files, priority): (Vec<String>, &str),
    ) -> Result<Option<String>, StoreError> {
        // The cluster it was meant for may have no agents any more.
        let there = |c: &&crate::run::Cluster| c.id == cluster && c.agents > 0;
        let Some(cluster) = self.ctx.settings.clusters.iter().find(there).map(|c| c.id.clone()).or(staffed(&self.ctx))
        else {
            return Ok(None);
        };
        let task = NewTask {
            key: "wave".into(),
            cluster,
            title,
            kind: "research".into(),
            priority: priority.into(),
            deps: Vec::new(),
            data: TaskData { description, files, created_by: FOR_PLAN.into(), ..TaskData::default() },
        };
        added(&self.ctx, task).await
    }
}

/// The task `id`, or an open one of the wave for `file` that the controller did not get to write down.
pub(super) fn found<'a>(id: Option<&str>, file: &str, tasks: &'a [TaskRow]) -> Option<&'a TaskRow> {
    match id {
        Some(id) => tasks.iter().find(|t| t.id == id),
        None => {
            tasks.iter().find(|t| t.plans() && t.state.is_open() && t.data.files.first().is_some_and(|f| f == file))
        }
    }
}
