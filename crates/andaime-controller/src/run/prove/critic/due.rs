//! What the critic judges next, and how much of it at once.

use super::super::draft::only_run;
use super::super::round::idle_first;
use super::lens::Product;
use super::look::Look;
use super::memory::Memory;
use super::of::Of;
use super::page::{self, Page};
use super::part::Part;
use super::{AT_ONCE, Critic, FOR_LOOKS, PAGES, Recipe};
use crate::run::control::held;
use crate::run::gate::a_round;
use crate::run::{repo, shown};
use andaime_agent::Role;
use andaime_store::{TaskRow, TaskState};
use std::collections::HashMap;
use std::sync::Arc;

impl Critic {
    /// How much may be judged at once now: no more than there are builders without work. Whose piece
    /// waits for the merge gate is free for another. None, not even for [`Self::has_place`], while more
    /// stands there than it takes in two rounds: what waits longer is overtaken by the changes of others.
    pub(super) async fn room(&self, open: &[TaskRow]) -> Option<usize> {
        let in_gate = open.iter().filter(|t| t.state == TaskState::Gate).count();
        if in_gate >= a_round(&self.ctx, self.exec.workers().len()).await.saturating_mul(2) {
            return None;
        }
        let builders = || self.ctx.settings.clusters.iter().filter(|c| c.role == Role::Builder);
        let seats: usize = builders().map(|c| usize::try_from(c.agents).unwrap_or(0)).sum();
        let taken = open.iter().filter(|t| t.state != TaskState::Gate && builders().any(|c| c.id == t.cluster)).count();
        Some(seats.saturating_sub(taken).min(AT_ONCE))
    }

    /// Whether one of the types of agents may begin though no builder is without work: one at a time always
    /// may. A project that never runs out of work would otherwise never hear from its red team.
    pub(super) fn has_place(&self) -> bool {
        !self.looks.values().any(|look| look.of.is_type())
    }

    /// The workers where the product can be used with nothing getting out, the least busy first.
    pub(super) fn who_seals(&self) -> Vec<String> {
        let dir = repo::preflight_dir(&self.ctx.settings.project, "x", "0", "x");
        let mut workers = idle_first(&self.ctx, self.exec.as_ref());
        workers.retain(|w| self.exec.seals(w, &dir));
        workers
    }

    /// How the product is started for somebody to use it now, if it has a recipe and some worker can close it off.
    async fn runs(&self) -> Option<Recipe> {
        let settings = &self.ctx.settings;
        let can = settings.sandbox.is_some() && !settings.only_reads() && !self.who_seals().is_empty();
        let recipe = if can { super::super::recipe(&self.ctx).await.ok().flatten() } else { None };
        recipe.map(|(_, recipe)| recipe)
    }

    /// Everything that can be judged: the pages, those opened most often first, the other questions about the
    /// outcomes that `works` names, and what somebody is to use the product for, unless the owner holds them.
    pub(super) async fn all(&self, memory: &Memory, works: &[(String, String)]) -> [Vec<Of>; 3] {
        // One page may have been opened with several things of its kind, such as three orders.
        let mut pages: Vec<Vec<Page>> = Vec::new();
        if self.ctx.settings.pages.watched() {
            for tour in shown::tours(&self.ctx, PAGES, 0, &[]).await {
                for page in (0..tour.pages.len()).filter_map(|n| Page::of(&tour, n)) {
                    let page = page.known_as(memory.parts.keys());
                    let same = |same: &&mut Vec<Page>| same.iter().any(|p| page::same_page(&p.name, &page.name));
                    match pages.iter_mut().find(same) {
                        Some(same) => same.push(page),
                        None => pages.push(vec![page]),
                    }
                }
            }
        }
        let recipe = self.runs().await;
        let served = !only_run(recipe.as_ref());
        let product = Product { pages: !pages.is_empty(), runs: recipe.is_some(), served };
        let on = |key: &str| self.ctx.settings.critic.has(key);
        let (mut parts, mut trials) = (Vec::new(), Vec::new());
        for part in Part::all(works, product, on) {
            match part.hands() {
                Some((key, _)) if held(&self.ctx, &self.ctx.names.of(key)).await => {}
                Some(_) => trials.push(Of::Part(part)),
                None => parts.push(Of::Part(part)),
            }
        }
        // One that did not come up is opened with the next of them.
        let pick = |same: Vec<Page>| {
            let first = same.first()?.name.clone();
            let fails = memory.parts.get(&first).map_or(0, |b| usize::try_from(b.fails).unwrap_or(0));
            let page = same.get(fails.checked_rem(same.len())?)?;
            Some(Of::Page(page.clone().known_as(std::iter::once(&first))))
        };
        [pages.into_iter().filter_map(pick).collect(), parts, trials]
    }

    /// A look at `of`, unless somebody judges it or works on it now, maybe on one of the pieces that its task
    /// was split into.
    fn look(&self, of: Of, memory: &Memory, open: &[TaskRow], main: &str) -> Option<Look> {
        let before = memory.parts.get(&of.name()).cloned().unwrap_or_default();
        let piece = |t: &TaskRow| t.data.lineage_root.as_ref().is_some_and(|root| *root == before.task);
        let at_work = self.looks.values().any(|l| l.of.name() == of.name())
            || open.iter().any(|t| piece(t) || t.data.created_by == FOR_LOOKS && t.title == of.title());
        (!at_work).then(|| Look {
            of,
            before,
            since: Vec::new(),
            main: main.to_owned(),
            worker: String::new(),
            dir: String::new(),
            court: String::new(),
            made: Arc::default(),
            ids: String::new(),
        })
    }

    /// What is to be judged on `main`: a page, another question about an outcome, somebody who uses the
    /// product, a page, and so on.
    pub(super) async fn due(
        &self,
        memory: &Memory,
        open: &[TaskRow],
        works: &[(String, String)],
        main: &str,
    ) -> Vec<Look> {
        let due = |of: Of| {
            let due = memory.parts.get(&of.name()).is_none_or(|b| b.is_due(main, of.rounds()));
            due.then(|| self.look(of, memory, open, main)).flatten()
        };
        let mut kinds = self.all(memory, works).await.map(|of| of.into_iter().filter_map(due));
        let mut due = Vec::new();
        loop {
            let before = due.len();
            due.extend(kinds.iter_mut().filter_map(Iterator::next));
            if due.len() == before {
                return due;
            }
        }
    }

    /// What of `all` was judged to the end, but by files that are others on `main`.
    pub(super) async fn outdated(&self, all: Vec<Of>, memory: &Memory, open: &[TaskRow], main: &str) -> Vec<Look> {
        let (repos, project, shown) = (&self.ctx.repos, &self.ctx.settings.project, &self.ctx.settings.pages);
        let mut changed: HashMap<String, Vec<String>> = HashMap::new();
        let mut outdated = Vec::new();
        for of in all {
            let Some(before) = memory.parts.get(&of.name()).filter(|b| !b.is_due(main, of.rounds())) else { continue };
            if before.main == main {
                continue;
            }
            if !changed.contains_key(&before.main) {
                let files = repos.changed_files(project, &before.main, main).await.unwrap_or_default();
                changed.insert(before.main.clone(), files);
            }
            let Some(files) = changed.get(&before.main) else { continue };
            let hit = match of {
                Of::Page(_) => {
                    before.outdated_by(&files.iter().filter(|f| shown.shows(f)).cloned().collect::<Vec<_>>())
                }
                Of::Part(_) => before.outdated_by(files),
            };
            if let Some(since) = hit
                && let Some(look) = self.look(of, memory, open, main)
            {
                outdated.push(Look { since, ..look });
            }
        }
        outdated
    }
}
