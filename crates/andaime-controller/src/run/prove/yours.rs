//! What only the owner can judge: the outcomes of the kind [`APPROVAL`], such as "the pages look
//! finished".
//!
//! No test says whether one of these works, so the owner is asked once there is something to see: what
//! it needs works, and the critic has nothing more to say about its pages or had a day for it. The card
//! on their desk shows the pages of main as they are. A yes makes the outcome work until its words
//! change. What they want to be different becomes work at once, and when that ended they are asked
//! again, with new pictures. A document it speaks of that nobody wrote yet, such as the README, is written
//! before they are asked: there would be nothing to look at.
//!
//! Nothing waits for them: an outcome they were asked about and did not answer does not keep the project
//! from being done ([`super::all_work`]).

use super::critic::is_through_with;
use super::look::{self, card};
use super::next::lost;
use super::write::{give_up, pieces};
use super::{Standing, is_there, standing};
use crate::git::MAIN;
use crate::run::control::quote;
use crate::run::desk::{Action, CardOption, card_options};
use crate::run::done::is_done;
use crate::run::gate::{GateError, GateExec};
use crate::run::repo::gist;
use crate::run::shots::{Shot, Shots, page};
use crate::run::{Cluster, RunCtx, RunEvent, shown, wait_while_paused};
use andaime_agent::Role;
use andaime_store::{
    CardRow, CardState, FOR_OUTCOMES, NewTask, OutcomeData, OutcomeRow, OutcomeState, OwnerLook, ProofRunRow,
    StoreError, TaskData, TaskRow, TaskState, now_ms,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

/// How often it looks whether there is something to ask.
const ASKS: Duration = Duration::from_secs(60);
/// So long the critic may work on the pages before the owner is asked all the same.
const CRITIC_HAS_MS: i64 = 24 * 3_600_000;
/// So long it waits for new pictures after a change the owner asked for.
const PICTURES_WITHIN_MS: i64 = 2 * 3_600_000;
/// So long an answer takes at most until it is kept.
const ANSWERED_WITHIN_MS: i64 = 60_000;
/// The most pages of the product that are known, and the most a card shows.
const PAGES: usize = 40;
const SHOWN: usize = 6;
/// The letters a word keeps at least when its ending goes.
const STEM: usize = 4;
/// The documents people name without an ending.
const DOCUMENTS: [&str; 6] = ["README", "CHANGELOG", "CONTRIBUTING", "INSTALL", "LICENSE", "MANUAL"];
const FIRST_PAGE: [&str; 5] = ["home", "homepage", "landing", "front page", "start page"];

/// What it remembers of each outcome over a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Known {
    /// Since when there is something to see. 0: there is nothing yet.
    since: i64,
    /// The card it was asked with last.
    card: Option<i64>,
    /// When the owner's last wish became work.
    changed: i64,
    /// What of it nobody got done, and why.
    not_done: Vec<String>,
}

type Memory = BTreeMap<String, Known>;

/// Asks the owner about what only they can judge, and makes work of what they say, until the run ends.
/// It listens from this call on.
pub fn run_yours(ctx: RunCtx, exec: Arc<dyn GateExec>) -> impl Future<Output = ()> + Send {
    let (events, desk) = (ctx.events.subscribe(), ctx.events.subscribe());
    asks_on(Yours { ctx, exec, shots: Shots::default() }, events, desk)
}

async fn asks_on(yours: Yours, mut events: broadcast::Receiver<RunEvent>, mut desk: broadcast::Receiver<RunEvent>) {
    loop {
        if is_done(&yours.ctx).await || !wait_while_paused(&yours.ctx, &mut events).await {
            return;
        }
        match yours.go(now_ms()).await {
            Ok(()) | Err(GateError::Stopped) => {}
            Err(error) => tracing::warn!(%error, "the owner could not be asked for their look"),
        }
        tokio::select! {
            () = yours.ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(ASKS) => {}
            () = answered(&mut desk) => {}
        }
    }
}

/// Waits until something happens on the owner's desk.
async fn answered(desk: &mut broadcast::Receiver<RunEvent>) {
    loop {
        match desk.recv().await {
            Ok(RunEvent::Desk) | Err(broadcast::error::RecvError::Lagged(_)) => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Closed) => return std::future::pending().await,
        }
    }
}

/// Why an outcome waits or is stuck, in words for the owner.
pub(crate) fn why(row: &OutcomeRow) -> &str {
    let look = &row.data.look;
    match row.data.is_approval() {
        false => &row.why,
        true if !look.change.is_empty() => "what you want to be different becomes work",
        true if look.is_open() => "have a look and say whether it is finished",
        true => look::WAITS_FOR_EYES,
    }
}

/// The owner says that `id` looks finished. `false`: there is no such outcome any more.
///
/// # Errors
/// The store or git failed.
pub(crate) async fn good(ctx: &RunCtx, id: &str) -> Result<bool, GateError> {
    let commit = ctx.repos.rev(&ctx.settings.project, MAIN).await?.unwrap_or_default();
    Ok(said(ctx, id, |look| OwnerLook { yes: Some(commit), change: String::new(), ..look }).await?)
}

/// The owner says what of `id` they want to be different: it becomes work at the next look. `false`:
/// there is no such outcome any more.
///
/// # Errors
/// The store failed.
pub(crate) async fn change(ctx: &RunCtx, id: &str, words: &str) -> Result<bool, StoreError> {
    said(ctx, id, |_| OwnerLook { change: words.to_owned(), ..OwnerLook::default() }).await
}

async fn said(ctx: &RunCtx, id: &str, with: impl FnOnce(OwnerLook) -> OwnerLook) -> Result<bool, StoreError> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let mut rows = store.outcomes(project).await?;
    rows.retain(|row| row.id == id && row.state != OutcomeState::Retired);
    let Some(row) = rows.pop() else { return Ok(false) };
    let kept = store.set_owner_look(project, id, with(row.data.look)).await?;
    ctx.emit(RunEvent::Run);
    Ok(kept)
}

/// The outcome whose looks `card` asks about.
pub(crate) fn asked_by(card: &CardRow) -> Option<String> {
    card_options(card).into_iter().find_map(|o| match o.action {
        Action::Look { id, .. } => Some(id),
        _ => None,
    })
}

/// The pictures for the card about `data`: those of its pages, or of the newest where none is named.
pub(crate) fn pictures(data: &OutcomeData, mut shots: Vec<Shot>) -> Vec<Shot> {
    let known: Vec<String> = shots.iter().map(|s| s.page.clone()).collect();
    let pages = about(data, &known);
    if !pages.is_empty() {
        let place = |s: &Shot| pages.iter().position(|p| *p == s.page);
        shots.retain(|s| place(s).is_some());
        shots.sort_by_key(place);
    }
    shots.truncate(SHOWN);
    shots
}

struct Yours {
    ctx: RunCtx,
    exec: Arc<dyn GateExec>,
    shots: Shots,
}

impl Yours {
    fn key(&self) -> String {
        format!("yours.{}", self.ctx.run_id)
    }

    async fn go(&self, now: i64) -> Result<(), GateError> {
        let store = &self.ctx.store;
        let all = super::list(&self.ctx).await?;
        let text = store.meta(&self.key()).await?;
        let before: Memory = text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let mut memory = Memory::new();
        for (row, _) in all.iter().filter(|(row, _)| row.data.is_approval()) {
            let mut known = before.get(&row.id).cloned().unwrap_or_default();
            let done = self.see_to(row, &all, &mut known, now).await;
            memory.insert(row.id.clone(), known);
            if let Err(error) = done {
                tracing::warn!(outcome = %row.id, %error, "the owner could not be asked about an outcome");
            }
        }
        for known in before.iter().filter(|(id, _)| !memory.contains_key(*id)).map(|(_, known)| known) {
            self.take_off(known.card, "it is not asked for any more").await?;
        }
        if memory != before {
            let text = serde_json::to_string(&memory).map_err(|_| StoreError::Encode("what the owner is asked"))?;
            store.set_meta(&self.key(), &text).await?;
        }
        Ok(())
    }

    async fn take_off(&self, card: Option<i64>, why: &str) -> Result<(), StoreError> {
        if let Some(id) = card
            && self.ctx.store.close_card(id, why).await?
        {
            self.ctx.emit(RunEvent::Desk);
        }
        Ok(())
    }

    /// Does what is next for `row`: makes work of what the owner said, or asks them.
    async fn see_to(
        &self,
        row: &OutcomeRow,
        all: &[(OutcomeRow, Option<ProofRunRow>)],
        known: &mut Known,
        now: i64,
    ) -> Result<(), GateError> {
        let store = &self.ctx.store;
        let look = &row.data.look;
        if let Some(card) = known.card.filter(|_| !look.is_open()) {
            // It was answered in another way, or its words are others now.
            self.take_off(Some(card), "it is not asked any more").await?;
            (known.card, known.since) = (None, 0);
        }
        if look.yes.is_some() {
            return Ok(());
        }
        if !look.change.is_empty() {
            *known = Known { changed: now, ..Known::default() };
            return self.to_work(row).await;
        }
        if look.is_open() && known.card.is_none() {
            // An earlier run asked: its card is gone with it.
            store.set_owner_look(&row.project, &row.id, OwnerLook::default()).await?;
        }
        if let Some(card) = known.card {
            let there = store.card(card).await?;
            let waits = |c: &CardRow| match c.state {
                CardState::Open => true,
                CardState::Answered => now.saturating_sub(c.answered_at.unwrap_or(0)) < ANSWERED_WITHIN_MS,
                _ => false,
            };
            if there.as_ref().is_some_and(waits) {
                return Ok(());
            }
        }
        let mut tasks = pieces(store.outcome_tasks(self.ctx.run_id, &row.id).await?);
        tasks.retain(|t| t.state.is_open() || t.updated_at >= known.changed);
        for task in tasks.iter().filter(|t| lost(t, now)) {
            let why = task.data.last_failure.as_ref().map(|f| f.reason.trim()).filter(|r| !r.is_empty());
            let why = why.unwrap_or("nobody got on with it");
            give_up(&self.ctx, task, why).await?;
            let wish = task.title.split_once(": ").map_or(task.title.as_str(), |(_, wish)| wish);
            known.not_done.push(format!("Not done: {wish} ({}).", gist(why)));
        }
        if tasks.iter().any(|t| t.state.is_open())
            || !something_to_see(row, all)
            || self.is_written_first(row, known).await?
        {
            known.since = 0;
            return Ok(());
        }
        if known.since == 0 {
            known.since = now;
        }
        if !self.is_good_enough(row, &tasks, now.saturating_sub(known.since), now).await? {
            return Ok(());
        }
        known.card = Some(self.ask(row, &known.not_done).await?);
        store.set_owner_look(&row.project, &row.id, OwnerLook { asked: now, ..OwnerLook::default() }).await?;
        tracing::info!(outcome = %row.id, "the owner is asked for their look");
        self.ctx.emit(RunEvent::Run);
        Ok(())
    }

    /// Whether a document that `row` speaks of has to be written before anybody can look at it. One that was asked
    /// for and is still not there is named to the owner.
    ///
    /// Seen live: the owner was asked whether a stranger gets along with the README alone, and there was none.
    async fn is_written_first(&self, row: &OutcomeRow, known: &mut Known) -> Result<bool, GateError> {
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
        Ok(super::add_task(ctx, task).await?)
    }

    /// Whether it may be shown: the critic is through with it, or had its time. After a change the owner
    /// asked for, new pictures are all it takes.
    async fn is_good_enough(
        &self,
        row: &OutcomeRow,
        tasks: &[TaskRow],
        waited: i64,
        now: i64,
    ) -> Result<bool, GateError> {
        let ctx = &self.ctx;
        let pages = about(&row.data, &self.pages().await?);
        let landed = tasks.iter().filter(|t| t.state == TaskState::Merged).map(|t| t.updated_at).max();
        if let Some(landed) = landed {
            let shots = self.shots.of_main(&ctx.store, &row.project, ctx.run_id).await?;
            let anew = |page: &String| shots.iter().any(|s| s.page == *page && s.at > landed);
            return Ok(pages.iter().all(anew) || now.saturating_sub(landed) >= PICTURES_WITHIN_MS);
        }
        if !tasks.is_empty() || waited >= CRITIC_HAS_MS {
            return Ok(true);
        }
        let Some(main) = ctx.repos.rev(&row.project, MAIN).await? else { return Ok(false) };
        Ok(is_through_with(ctx, &self.exec, &main, &pages).await?)
    }

    /// The names of the product's pages: those its agents opened, and those main was seen with.
    async fn pages(&self) -> Result<Vec<String>, StoreError> {
        let ctx = &self.ctx;
        let shots = self.shots.of_main(&ctx.store, &ctx.settings.project, ctx.run_id).await?;
        let mut pages: Vec<String> = shots.into_iter().map(|s| s.page).collect();
        for path in shown::tours(ctx, PAGES, 0, &[]).await.iter().flat_map(|tour| &tour.pages) {
            let page = page(path);
            if !pages.contains(&page) {
                pages.push(page);
            }
        }
        Ok(pages)
    }

    /// Puts the question on the owner's desk.
    async fn ask(&self, row: &OutcomeRow, not_done: &[String]) -> Result<i64, StoreError> {
        let option = |key: &str, label: &str, consequence: &str, good: bool| CardOption {
            key: key.into(),
            label: label.into(),
            consequence: consequence.into(),
            recommended: good,
            action: Action::Look { id: row.id.clone(), good },
        };
        let options = [
            option("a", "Looks good", "It counts as done", true),
            option("b", "Change this", "What you write becomes work at once, and you are asked again after it", false),
        ];
        let steps = row.data.steps.iter().enumerate().map(|(n, step)| format!("{}. {}", n + 1, step.says));
        let details = steps.collect::<Vec<_>>().join("\n");
        let title = format!("Have a look: {}", row.data.says);
        let line = match not_done.is_empty() {
            true => "It is built. Nothing waits for your answer.".to_owned(),
            false => not_done.join(" "),
        };
        card(&self.ctx, &title, &line, &options, details, "").await
    }

    /// Makes work of what the owner wants to be different: a task for each page they name, or one for all
    /// of it.
    async fn to_work(&self, row: &OutcomeRow) -> Result<(), GateError> {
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

/// Whether what `row` is about is there: all it needs works. One that names nothing is about the whole
/// product: then something works, and nothing else can be made to work.
fn something_to_see(row: &OutcomeRow, all: &[(OutcomeRow, Option<ProofRunRow>)]) -> bool {
    let stands = |(row, last): &(OutcomeRow, Option<ProofRunRow>)| standing(row, last.as_ref());
    if row.data.all_needs().next().is_some() {
        return row.data.all_needs().all(|need| is_there(need, all));
    }
    let mut others: Vec<Standing> = all.iter().filter(|(row, _)| !row.data.is_approval()).map(stands).collect();
    let all_of_them = others.len();
    others.retain(|s| *s != Standing::Stuck && *s != Standing::Waits);
    (all_of_them == 0 || !others.is_empty()) && others.iter().all(|s| *s == Standing::Works)
}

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

/// The pages of `pages` that an outcome is about, in the order it names them.
fn about(data: &OutcomeData, pages: &[String]) -> Vec<String> {
    named(&all_words(data), pages)
}

/// All that an outcome says, and its steps.
fn all_words(data: &OutcomeData) -> String {
    let steps = data.steps.iter().flat_map(|s| s.names.iter().chain([&s.says]));
    let text: Vec<&str> = [&data.says].into_iter().chain(steps).map(String::as_str).collect();
    text.join("\n")
}

/// The documents that an outcome speaks of, each once: `README`, or a name that ends with `.md`.
fn documents(data: &OutcomeData) -> Vec<String> {
    let text = all_words(data);
    let words = text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-' | '/'));
    let mut found: Vec<String> = Vec::new();
    for word in words.map(|w| w.trim_matches(['.', '/', '-'])) {
        let is_one = DOCUMENTS.contains(&word) || word.strip_suffix(".md").is_some_and(|name| !name.is_empty());
        if is_one && !found.iter().any(|there| is_called(word, there) || is_called(there, word)) {
            found.push(word.to_owned());
        }
    }
    found
}

/// Whether `file` is the document people call `name`, wherever it lies: `docs/README.md` for `README`.
fn is_called(file: &str, name: &str) -> bool {
    let last = |path: &str| path.rsplit('/').next().unwrap_or_default().to_lowercase();
    let (file, name) = (last(file), last(name));
    file == name || file.split('.').next() == Some(name.as_str())
}

/// The pages of `pages` that `text` names, by their address or the words in it, in that order. A word
/// that no page is called by stands for the pages below it: "dashboard" for `/dashboard/servers`.
fn named(text: &str, pages: &[String]) -> Vec<String> {
    let words = plain_words(text);
    let place = |name: &str| {
        let name = plain_words(name);
        (!name.is_empty()).then(|| words.windows(name.len()).position(|w| w == name)).flatten()
    };
    let last = |page: &str| page.rsplit('/').next().map(plain_words).unwrap_or_default();
    let mut found: Vec<(usize, &String)> = Vec::new();
    for page in pages {
        let at = if page == "/" {
            let sign = |c: char| !c.is_alphanumeric() && c != '/';
            let first = FIRST_PAGE.iter().filter_map(|name| place(name)).min();
            first.or_else(|| text.split_whitespace().position(|word| word.trim_matches(sign) == "/"))
        } else {
            let parts: Vec<&str> = page.split('/').filter(|p| !p.is_empty()).collect();
            let below = |part: &&str| !pages.iter().any(|other| last(other) == plain_words(part));
            let own = parts.last().into_iter().copied();
            own.chain(parts.iter().copied().filter(below)).filter_map(place).min()
        };
        found.extend(at.map(|at| (at, page)));
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, page)| page.clone()).collect()
}

/// The words of `text` in small letters, each without its ending: one page of prices is called "price",
/// "prices" and "pricing".
fn plain_words(text: &str) -> Vec<String> {
    let words = text.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().any(char::is_alphabetic));
    let plain = |word: &str| {
        let word = word.to_lowercase();
        let one = word.strip_suffix('s').unwrap_or(&word);
        let stem = one.strip_suffix("ing").or_else(|| one.strip_suffix('e'));
        stem.filter(|stem| stem.chars().count() >= STEM).unwrap_or(one).to_owned()
    };
    words.map(plain).collect()
}

#[cfg(test)]
#[path = "yours_tests.rs"]
mod tests;
