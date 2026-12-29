//! What the owner wants to be different, and what has to be written before they can look, as work for builders.

use super::names::{about, documents, is_called, named};
use super::{Known, Yours};
use crate::git::MAIN;
use crate::run::control::quote;
use crate::run::gate::GateError;
use crate::run::prove::add_task;
use crate::run::{Cluster, RunEvent};
use andaime_agent::Role;
use andaime_store::{FOR_OUTCOMES, NewTask, OutcomeData, OutcomeRow, OwnerLook, TaskData};

/// What the owner wants to be different, for one agent.
#[derive(Debug, PartialEq, Eq)]
struct Wish {
    /// The pages it is about; none where the product has none, or they are not known.
    pages: Vec<String>,
    /// Those that others see to meanwhile.
    others: Vec<String>,
    /// What the owner said of no page in particular belongs to it.
    rest: bool,
}

impl Wish {
    fn all(data: &OutcomeData, words: &str, pages: &[String]) -> Vec<Self> {
        let named = named(words, pages);
        if named.is_empty() {
            return vec![Self { pages: about(data, pages), others: Vec::new(), rest: true }];
        }
        let one = |(n, page): (usize, &String)| Self {
            pages: vec![page.clone()],
            others: named.iter().filter(|p| *p != page).cloned().collect(),
            rest: n == 0,
        };
        named.iter().enumerate().map(one).collect()
    }

    fn title(&self, id: &str) -> String {
        match self.pages.as_slice() {
            [page] => format!("{id}: change the page {page} as the owner asks"),
            _ => format!("{id}: change it as the owner asks"),
        }
    }

    /// What its builder is told.
    fn told(&self, row: &OutcomeRow, words: &str) -> String {
        let said: Vec<String> = words.trim().lines().map(|line| format!("> {}", line.trim_end())).collect();
        let mut s = format!(
            "The owner looked at the finished product for this: {}. They want something to be different, in their own \
             words:\n\n{}\n\n",
            quote(&row.data.says, 400),
            said.join("\n")
        );
        let list = |pages: &[String]| pages.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ");
        match (self.pages.is_empty(), self.others.is_empty()) {
            (true, _) => s.push_str("Do all of it. "),
            (false, true) => s += &format!("Do all of it. They were shown {}. ", list(&self.pages)),
            (false, false) => {
                s += &format!("Your part is what they say about {}. ", list(&self.pages));
                s.push_str(match self.rest {
                    true => "What they say about no page in particular is yours too. ",
                    false => "Somebody else does what they say about no page in particular. ",
                });
                s += &format!("Others see to {} meanwhile: leave these alone. ", list(&self.others));
            }
        }
        s.push_str(
            "Take them at their word, and where they leave something open choose what fits the rest of the product. \
             Look at it before and after, on a phone and on a desktop where it is a page: they are shown the result and \
             asked again. Say in your report what you changed for each thing they named.",
        );
        s
    }
}

impl Yours {
    /// Whether a document that `row` speaks of has to be written before anybody can look at it. One that was asked
    /// for and is still not there is named to the owner.
    ///
    /// Seen live: the owner was asked whether a stranger gets along with the README alone, and there was none.
    pub(super) async fn is_written_first(&self, row: &OutcomeRow, known: &mut Known) -> Result<bool, GateError> {
        let ctx = &self.ctx;
        let named = documents(&row.data);
        let Some(main) = ctx.repos.rev(&row.project, MAIN).await?.filter(|_| !named.is_empty()) else {
            return Ok(false);
        };
        let files = ctx.repos.names(&row.project, &main, "").await?;
        let asked_for = ctx.store.outcome_tasks(ctx.run_id, &row.id).await?;
        let mut writes = false;
        for name in named.iter().filter(|name| !files.iter().any(|file| is_called(file, name))) {
            let title = format!("{}: write the {name}", row.id);
            if asked_for.iter().any(|t| t.title == title) {
                let told = format!("There is no {name}: nobody got it done.");
                if !known.not_done.contains(&told) {
                    known.not_done.push(told);
                }
                continue;
            }
            let steps: Vec<String> =
                row.data.steps.iter().map(|step| format!("- {}\n", quote(&step.says, 300))).collect();
            let told = format!(
                "The owner alone judges this: {}. They read the {name} for it, and there is none yet.\n\n{}\nWrite it \
                 for somebody who never saw this product: what it is, how to get it, the first thing to do with it and \
                 what they see then. Try every command of it in an empty folder, in that order, and take only what works \
                 on main today. When it is there the owner is asked to look.",
                quote(&row.data.says, 400),
                steps.concat()
            );
            let file = if name.contains('.') { name.clone() } else { format!("{name}.md") };
            writes |= self.piece(row, title, told, vec![file]).await?;
        }
        Ok(writes)
    }

    /// Adds work on `row`. `false`: it cannot be added now, or nobody builds.
    async fn piece(
        &self,
        row: &OutcomeRow,
        title: String,
        description: String,
        files: Vec<String>,
    ) -> Result<bool, GateError> {
        let ctx = &self.ctx;
        let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
        let Some(cluster) = ctx.settings.clusters.iter().filter(builds).max_by_key(|c| c.agents) else {
            return Ok(false);
        };
        let task = NewTask {
            key: "wish".into(),
            cluster: cluster.id.clone(),
            title,
            kind: "build".into(),
            priority: "path".into(),
            deps: Vec::new(),
            data: TaskData {
                description,
                files,
                outcome: Some(row.id.clone()),
                lease_mode: ctx.settings.lease_policy.mode(),
                created_by: FOR_OUTCOMES.into(),
                ..TaskData::default()
            },
        };
        Ok(add_task(ctx, task).await?)
    }

    /// Makes work of what the owner wants to be different: a task for each page they name, or one for all
    /// of it.
    pub(super) async fn to_work(&self, row: &OutcomeRow) -> Result<(), GateError> {
        let ctx = &self.ctx;
        let words = &row.data.look.change;
        let pages = self.pages().await?;
        let there = ctx.store.outcome_tasks(ctx.run_id, &row.id).await?;
        for wish in Wish::all(&row.data, words, &pages) {
            let title = wish.title(&row.id);
            // The controller stopped in the middle: what is there is not added twice.
            if there.iter().any(|t| t.state.is_open() && t.title == title) {
                continue;
            }
            let files = if wish.pages.is_empty() { Vec::new() } else { ctx.settings.pages.patterns().to_vec() };
            if !self.piece(row, title, wish.told(row, words), files).await? {
                return Ok(()); // the next look tries it again
            }
        }
        ctx.store.set_owner_look(&row.project, &row.id, OwnerLook::default()).await?;
        ctx.emit(RunEvent::Run);
        Ok(())
    }
}
