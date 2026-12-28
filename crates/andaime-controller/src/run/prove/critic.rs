//! The critic: while builders have nothing to do, what is finished is judged part by part, and each
//! that is not good enough yet becomes a task of its own.
//!
//! An outcome works when its test says so, and nobody asks further. Whether a page looks careless,
//! whether a customer reaches what belongs to another, what happens to the same request sent twice, or
//! whether a break would be noticed, no test of an outcome says. So the auditor takes one part and one
//! question at a time ([`Page`], [`Part`]) and names what a demanding colleague would send back. The
//! parts have little to do with each other, so they are mended side by side.
//!
//! A page is judged by its pictures. For all else the auditor only reads, so what it names is a claim:
//! the builder shows it first, with a test that fails because of it, and leaves what cannot be shown.
//!
//! What was found good is left alone, and nothing is judged more often than its rounds allow, until so
//! much of what it was judged by changed that the old verdict says little ([`Judged::outdated_by`]). So
//! it does not end with the first pass through a project that others keep changing, and it never judges
//! the same twice. It asks only while there is room, so no other work waits for it.

mod memory;
mod page;
mod part;

use self::memory::{Judged, Memory, came_of};
use self::page::Page;
use self::part::Part;
use super::round::{Site, least_busy};
use super::walk::who_shows;
use super::write::{give_up, why};
use super::{Standing, standing};
use crate::git::MAIN;
use crate::run::done::is_done;
use crate::run::gate::audit::{Audit, Question, judge};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, GateExec, a_round};
use crate::run::shown;
use crate::run::{Cluster, ModelRole, RunCtx, repo, skills, wait_while_paused};
use andaime_agent::Role;
use andaime_store::{Level, NewEvent, NewTask, StoreError, TaskData, TaskRow, TaskState, now_ms};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::task::{Id, JoinSet};
use tokio::time::Instant;

/// How often it asks itself whether there is room for more.
const ASKS: Duration = Duration::from_secs(60);
/// How often it asks what was judged so long ago that it has to be judged again.
const AGAIN: Duration = Duration::from_secs(3 * 60);
/// The most pages of a project that are judged, those opened most often first.
const PAGES: usize = 40;
/// So much is judged at once, and so many pages of it: each of those builds the product first.
const AT_ONCE: usize = 8;
const PAGES_AT_ONCE: usize = 4;
/// The most faults of one part in one task.
const NAMED: usize = 6;
/// The most files named that changed since the last time.
const SINCE: usize = 30;
/// One judgment gets this long; that of a page builds and shows it too.
const BUDGET: Duration = Duration::from_secs(900);
const PAGE_BUDGET: Duration = Duration::from_secs(1200);
/// How the critic begins when a page did not come up, for it runs without the rest of the product.
const CANNOT_SEE: &str = "cannot see";
/// A task of its own that is paused so long is given up: the next look starts anew.
const PAUSED_MS: i64 = 45 * 60_000;
/// Who made its tasks.
const FOR_LOOKS: &str = andaime_store::FOR_LOOKS;

/// Judges what is finished in a run while there is room, until the run ends.
pub async fn run_critic(ctx: RunCtx, exec: Arc<dyn GateExec>) {
    let mut events = ctx.events.subscribe();
    let mut critic = Critic::new(ctx, exec);
    loop {
        if is_done(&critic.ctx).await || !wait_while_paused(&critic.ctx, &mut events).await {
            return;
        }
        match critic.go().await {
            Ok(()) | Err(GateError::Stopped) => {}
            Err(error) => tracing::warn!(%error, "what is finished could not be judged"),
        }
        tokio::select! {
            () = critic.ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(ASKS) => {}
        }
    }
}

/// What came of one look.
#[derive(Debug, PartialEq, Eq)]
enum Said {
    /// What the critic would send back; nothing for what is good.
    Faults(Vec<String>),
    /// There was no verdict.
    Nothing,
    /// It was cut short by something that has nothing to do with it.
    Later,
}

/// Whether the critic has nothing more to judge in what works at `main`: until then the project is not
/// done, though all outcomes work. Without an auditor nobody is waited for.
///
/// # Errors
/// The store failed.
pub(crate) async fn is_through(ctx: &RunCtx, exec: &Arc<dyn GateExec>, main: &str) -> Result<bool, StoreError> {
    Ok(left(ctx, exec, main).await? == (0, 0))
}

/// How many parts of what works at `main` are judged now, and how many wait for that.
///
/// # Errors
/// The store failed.
pub(crate) async fn left(ctx: &RunCtx, exec: &Arc<dyn GateExec>, main: &str) -> Result<(usize, usize), StoreError> {
    if ctx.models.routes(ModelRole::Audit).is_err() {
        return Ok((0, 0));
    }
    let critic = Critic::new(ctx.clone(), Arc::clone(exec));
    let memory = critic.memory().await?;
    let due = critic.due(&memory, &[], &critic.works().await?, main).await.len();
    Ok((memory.going, due.saturating_sub(memory.going)))
}

/// Whether nothing of `pages`, by their names, is judged or mended any more; without any, nothing at all.
///
/// # Errors
/// The store failed.
pub(crate) async fn is_through_with(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    main: &str,
    pages: &[String],
) -> Result<bool, StoreError> {
    if ctx.models.routes(ModelRole::Audit).is_err() {
        return Ok(true);
    }
    let open = ctx.store.open_tasks(ctx.run_id).await?;
    let mends = |t: &TaskRow| pages.is_empty() || t.title.split(' ').any(|word| pages.iter().any(|p| p == word));
    if open.iter().any(|t| t.data.created_by == FOR_LOOKS && mends(t)) {
        return Ok(false);
    }
    if pages.is_empty() {
        return is_through(ctx, exec, main).await;
    }
    let critic = Critic::new(ctx.clone(), Arc::clone(exec));
    let due = critic.due(&critic.memory().await?, &[], &[], main).await;
    Ok(!due.iter().any(|look| pages.contains(&look.of.name())))
}

struct Critic {
    ctx: RunCtx,
    exec: Arc<dyn GateExec>,
    going: JoinSet<Said>,
    /// What is judged now, by the task that does it.
    looks: HashMap<Id, Arc<Look>>,
    /// Main as it was when nothing was left to judge, and how many outcomes worked.
    all_judged: Option<(String, usize)>,
    /// When it last asked what is out of date.
    again: Option<Instant>,
    /// The checkouts of the controller before this one are cleaned.
    clean: bool,
    /// The checkouts that are there now.
    places: Vec<Place>,
}

/// A checkout of main, for all looks on its worker that only read. One at a page builds the product and
/// leaves its data behind, so it gets a checkout of its own.
struct Place {
    worker: String,
    dir: String,
    main: String,
    shared: bool,
    /// It is there. The first look makes it, and the others wait for that.
    made: Arc<OnceCell<()>>,
}

impl Critic {
    fn new(ctx: RunCtx, exec: Arc<dyn GateExec>) -> Self {
        Self {
            ctx,
            exec,
            going: JoinSet::new(),
            looks: HashMap::new(),
            all_judged: None,
            again: None,
            clean: false,
            places: Vec::new(),
        }
    }

    fn key(&self) -> String {
        format!("critic.{}", self.ctx.run_id)
    }

    async fn memory(&self) -> Result<Memory, StoreError> {
        let text = self.ctx.store.meta(&self.key()).await?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
    }

    async fn keep(&self, memory: &Memory) -> Result<(), StoreError> {
        let text = serde_json::to_string(memory).map_err(|_| StoreError::Encode("what the critic remembers"))?;
        self.ctx.store.set_meta(&self.key(), &text).await
    }

    /// Takes the verdicts that came, and has more judged if there is room.
    async fn go(&mut self) -> Result<(), GateError> {
        self.clean_up().await?;
        while let Some(ended) = self.going.try_join_next_with_id() {
            let (id, said) = ended.unwrap_or_else(|error| {
                tracing::warn!(%error, "a part was not judged to the end");
                (error.id(), Said::Nothing)
            });
            if let Some(look) = self.looks.remove(&id) {
                self.take(&look, said).await?;
            }
        }
        if self.ctx.models.routes(ModelRole::Audit).is_err() {
            return Ok(());
        }
        let mut open = self.ctx.store.open_tasks(self.ctx.run_id).await?;
        for task in open.extract_if(.., |t| lost(t, now_ms())) {
            give_up(&self.ctx, &task, &why(&task)).await?;
        }
        let room = self.room(&open).await;
        let Some(main) = self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await? else { return Ok(()) };
        self.leave((room > 0).then_some(&main)).await?;
        if room == 0 {
            return Ok(());
        }
        let works = self.works().await?;
        let state = (main, works.len());
        if self.going.is_empty() && self.all_judged.as_ref() == Some(&state) {
            return Ok(());
        }
        let mut memory = self.memory().await?;
        let mut due = self.due(&memory, &open, &works, &state.0).await;
        let again = due.len() < room && self.again.is_none_or(|at| at.elapsed() >= AGAIN);
        if again {
            self.again = Some(Instant::now());
            due.extend(self.outdated(&memory, &open, &works, &state.0).await);
        }
        // Main moves a moment before the task that moved it ends: with one open, it is asked again.
        if again && due.is_empty() && self.going.is_empty() && open.iter().all(|t| t.data.created_by != FOR_LOOKS) {
            self.all_judged = Some(state);
            return self.leave(None).await;
        }
        for mut look in due {
            if self.going.len() >= room {
                break;
            }
            let shows = |look: &Look| matches!(look.of, Of::Page(_));
            if shows(&look) && self.looks.values().filter(|l| shows(l)).count() >= PAGES_AT_ONCE {
                continue;
            }
            // They are spread over the workers, for each page builds the product.
            let mine = |w: &String| self.looks.values().filter(|l| l.worker == *w).count();
            let worker = if shows(&look) {
                who_shows(&self.ctx, self.exec.as_ref()).into_iter().min_by_key(mine)
            } else {
                least_busy(&self.ctx, self.exec.as_ref()).ok()
            };
            let Some(worker) = worker else { continue };
            look.ids = format!("critic.{}.{}", self.ctx.run_id, repo::new_ulid());
            let shared = !shows(&look);
            let there = |p: &&Place| p.shared && shared && p.worker == worker && p.main == look.main;
            if let Some(place) = self.places.iter().find(there) {
                (look.dir, look.made) = (place.dir.clone(), Arc::clone(&place.made));
            } else {
                look.dir = repo::settle_dir(&self.ctx.settings.project, self.ctx.run_id, 0, &repo::new_ulid());
                memory.places.push((worker.clone(), look.dir.clone()));
                let (dir, main, made) = (look.dir.clone(), look.main.clone(), Arc::clone(&look.made));
                self.places.push(Place { worker: worker.clone(), dir, main, shared, made });
            }
            look.worker = worker;
            memory.going = self.looks.len() + 1;
            self.keep(&memory).await?;
            let (look, ctx, exec) = (Arc::new(look), self.ctx.clone(), Arc::clone(&self.exec));
            let of = Arc::clone(&look);
            let going = self.going.spawn(async move {
                match look.go(&ctx, &exec).await {
                    Ok(said) => said,
                    Err(GateError::Stopped | GateError::NoWorker) => Said::Later,
                    Err(error) => {
                        tracing::warn!(part = %look.of.name(), %error, "a part could not be judged");
                        Said::Nothing
                    }
                }
            });
            self.looks.insert(going.id(), of);
        }
        Ok(())
    }

    /// The checkouts that were in use when the controller stopped.
    async fn clean_up(&mut self) -> Result<(), GateError> {
        if self.clean {
            return Ok(());
        }
        let mut memory = self.memory().await?;
        memory.going = 0;
        for (worker, dir) in std::mem::take(&mut memory.places) {
            enqueue_dir_clean(&self.ctx, &worker, &dir).await?;
        }
        self.keep(&memory).await?;
        self.clean = true;
        Ok(())
    }

    /// Cleans the checkouts nobody looks at any more. One that is shared stays while `main` is what it
    /// holds, for the next look.
    async fn leave(&mut self, main: Option<&String>) -> Result<(), GateError> {
        let used = |p: &Place| self.looks.values().any(|l| l.dir == p.dir);
        let stays = |p: &Place| used(p) || p.shared && p.made.initialized() && Some(&p.main) == main;
        let gone: Vec<Place> = self.places.extract_if(.., |p| !stays(p)).collect();
        if gone.is_empty() {
            return Ok(());
        }
        let mut memory = self.memory().await?;
        for place in &gone {
            enqueue_dir_clean(&self.ctx, &place.worker, &place.dir).await?;
            memory.places.retain(|(_, dir)| *dir != place.dir);
        }
        Ok(self.keep(&memory).await?)
    }

    /// How much may be judged at once now: no more than there are builders without work. Whose piece
    /// waits for the merge gate is free for another, until more stands there than it takes in two rounds:
    /// what waits longer is overtaken by the changes of others.
    async fn room(&self, open: &[TaskRow]) -> usize {
        let in_gate = open.iter().filter(|t| t.state == TaskState::Gate).count();
        if in_gate >= a_round(&self.ctx, self.exec.workers().len()).await.saturating_mul(2) {
            return 0;
        }
        let builders = || self.ctx.settings.clusters.iter().filter(|c| c.role == Role::Builder);
        let seats: usize = builders().map(|c| usize::try_from(c.agents).unwrap_or(0)).sum();
        let taken = open.iter().filter(|t| t.state != TaskState::Gate && builders().any(|c| c.id == t.cluster)).count();
        seats.saturating_sub(taken).min(AT_ONCE)
    }

    /// The outcomes that work, in order: their names and what each says. What the owner said yes to is
    /// judged.
    async fn works(&self) -> Result<Vec<(String, String)>, StoreError> {
        let mut works = super::list(&self.ctx).await?;
        works.retain(|(row, last)| !row.data.is_approval() && standing(row, last.as_ref()) == Standing::Works);
        Ok(works.into_iter().map(|(row, _)| (row.id, row.data.says)).collect())
    }

    /// Everything that can be judged: the pages, those opened most often first, and the other questions
    /// about the outcomes that `works` names.
    async fn all(&self, memory: &Memory, works: &[(String, String)]) -> [Vec<Of>; 2] {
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
        let parts = Part::all(works, !pages.is_empty()).into_iter().map(Of::Part).collect();
        // One that did not come up is opened with the next of them.
        let pick = |same: Vec<Page>| {
            let first = same.first()?.name.clone();
            let fails = memory.parts.get(&first).map_or(0, |b| usize::try_from(b.fails).unwrap_or(0));
            let page = same.get(fails.checked_rem(same.len())?)?;
            Some(Of::Page(page.clone().known_as(std::iter::once(&first))))
        };
        [pages.into_iter().filter_map(pick).collect(), parts]
    }

    /// A look at `of`, unless somebody judges it or works on it now.
    fn look(&self, of: Of, memory: &Memory, open: &[TaskRow], main: &str) -> Option<Look> {
        let at_work = self.looks.values().any(|l| l.of.name() == of.name())
            || open.iter().any(|t| t.data.created_by == FOR_LOOKS && t.title == of.title());
        let before = memory.parts.get(&of.name()).cloned().unwrap_or_default();
        (!at_work).then(|| Look {
            of,
            before,
            since: Vec::new(),
            main: main.to_owned(),
            worker: String::new(),
            dir: String::new(),
            made: Arc::default(),
            ids: String::new(),
        })
    }

    /// What is to be judged on `main`: a page, another question about an outcome, a page, and so on.
    async fn due(&self, memory: &Memory, open: &[TaskRow], works: &[(String, String)], main: &str) -> Vec<Look> {
        let due = |of: Of| {
            let due = memory.parts.get(&of.name()).is_none_or(|b| b.is_due(main, of.rounds()));
            due.then(|| self.look(of, memory, open, main)).flatten()
        };
        let [pages, parts] = self.all(memory, works).await;
        let (mut pages, mut parts) = (pages.into_iter().filter_map(due), parts.into_iter().filter_map(due));
        let mut due = Vec::new();
        loop {
            let pair = [pages.next(), parts.next()];
            if pair.iter().all(Option::is_none) {
                return due;
            }
            due.extend(pair.into_iter().flatten());
        }
    }

    /// What was judged to the end, but by files that are others on `main`.
    async fn outdated(&self, memory: &Memory, open: &[TaskRow], works: &[(String, String)], main: &str) -> Vec<Look> {
        let (repos, project, shown) = (&self.ctx.repos, &self.ctx.settings.project, &self.ctx.settings.pages);
        let mut changed: HashMap<String, Vec<String>> = HashMap::new();
        let mut outdated = Vec::new();
        for of in self.all(memory, works).await.into_iter().flatten() {
            let Some(before) = memory.parts.get(&of.name()).filter(|b| !b.goes_on(of.rounds())) else { continue };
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

    /// Notes what was said, and has it mended.
    async fn take(&self, look: &Look, said: Said) -> Result<(), GateError> {
        let mut memory = self.memory().await?;
        memory.going = self.looks.len();
        let mut judged = memory.parts.get(&look.of.name()).cloned().unwrap_or_default();
        match said {
            Said::Later => return Ok(self.keep(&memory).await?),
            Said::Nothing => judged.fails += 1,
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
                if let Some(task) = self.ask(look, &says).await? {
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
        let (title, detail) = of.good();
        let event = NewEvent {
            level: Level::Info,
            kind: "pages",
            subject: self.ctx.settings.project.clone(),
            title,
            detail,
            link: "overview",
        };
        if let Err(error) = self.ctx.store.add_event(event).await {
            tracing::warn!(%error, "could not say that a part is good");
        }
    }

    /// Adds the task that mends what `says` names; none if it could not be added.
    async fn ask(&self, look: &Look, says: &[String]) -> Result<Option<String>, StoreError> {
        let ctx = &self.ctx;
        let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
        let Some(cluster) = ctx.settings.clusters.iter().find(builds) else { return Ok(None) };
        let task = NewTask {
            key: "critic".into(),
            cluster: cluster.id.clone(),
            title: look.of.title(),
            kind: "build".into(),
            priority: "improve".into(),
            deps: Vec::new(),
            data: TaskData {
                description: look.of.told(says),
                files: match look.of {
                    Of::Page(_) => ctx.settings.pages.patterns().to_vec(),
                    Of::Part(_) => Vec::new(),
                },
                lease_mode: ctx.settings.lease_policy.mode(),
                created_by: FOR_LOOKS.into(),
                ..TaskData::default()
            },
        };
        let title = task.title.clone();
        if !super::add_task(ctx, task).await? {
            return Ok(None);
        }
        let open = ctx.store.open_tasks(ctx.run_id).await?;
        Ok(open.into_iter().rfind(|t| t.title == title).map(|t| t.id))
    }
}

/// Whether nobody gets on with a task that was only suggested: it was handed back, or paused for long.
fn lost(task: &TaskRow, now: i64) -> bool {
    let long = now.saturating_sub(task.updated_at) >= PAUSED_MS;
    task.suggested()
        && task.state == TaskState::Paused
        && (task.data.recovery_escalated || task.data.last_failure.is_some() || long)
}

fn unseen(says: &str) -> bool {
    says.trim_start_matches(['*', '`', '"', ' ']).to_lowercase().starts_with(CANNOT_SEE)
}

/// What is judged.
#[derive(Clone, Debug)]
enum Of {
    Page(Page),
    Part(Part),
}

impl Of {
    /// Its name in what is remembered.
    fn name(&self) -> String {
        match self {
            Self::Page(page) => page.name.clone(),
            Self::Part(part) => part.name(),
        }
    }

    /// The title of the task that mends it.
    fn title(&self) -> String {
        match self {
            Self::Page(page) => page.title(),
            Self::Part(part) => part.title(),
        }
    }

    /// So often is it judged. What is still said then is a matter of taste.
    fn rounds(&self) -> u32 {
        match self {
            Self::Page(_) => 3,
            Self::Part(_) => 2,
        }
    }

    /// What the critic is asked, who gets told what was `named` before, what `came` of the last of it, and
    /// what it was judged by that is another `since`.
    async fn asked(&self, ctx: &RunCtx, named: &[String], came: Option<&str>, since: &[String]) -> String {
        let mut s = match self {
            Self::Page(page) => page.asked(skills::for_pages(ctx).await.as_deref()),
            Self::Part(part) => part.asked(),
        };
        if !since.is_empty() {
            let _ = writeln!(
                s,
                "\n## Judged before\n\nSomebody judged this earlier, and it was done with then. Since that day these files \
                 changed, so begin with them: {}",
                since.iter().take(SINCE).map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")
            );
        }
        if !named.is_empty() {
            s.push_str(
                "\n## Named before\n\nThis was sent back earlier and worked on since. Name one of them again only if you \
                 still find it, and never ask for the opposite.\n\n",
            );
            for says in named {
                let _ = writeln!(s, "- {}", repo::first_line(says));
            }
            if let Some(came) = came {
                let _ = writeln!(s, "\nWhoever took the last of them reports: {came}");
            }
        }
        s
    }

    /// What the builder is told who mends what `says` names.
    fn told(&self, says: &[String]) -> String {
        match self {
            Self::Page(page) => page.told(says),
            Self::Part(part) => part.told(says),
        }
    }

    /// The news that it is good.
    fn good(&self) -> (String, String) {
        match self {
            Self::Page(page) => page.good(),
            Self::Part(part) => part.good(),
        }
    }
}

/// `says` as a numbered list.
fn numbered(says: &[String]) -> String {
    says.iter().zip(1..).fold(String::new(), |mut s, (says, n)| {
        let _ = write!(s, "\n{n}. {}\n", says.trim());
        s
    })
}

/// One look at something.
struct Look {
    of: Of,
    /// What is known of it from earlier rounds.
    before: Judged,
    /// What it was judged by and is another now, if that is why it is judged again.
    since: Vec<String>,
    main: String,
    /// Where it is judged: the worker, and the checkout there.
    worker: String,
    dir: String,
    /// Whether that is there already: see [`Place`].
    made: Arc<OnceCell<()>>,
    /// How the ids of its calls begin.
    ids: String,
}

impl Look {
    /// Has the auditor judge it.
    async fn go(&self, ctx: &RunCtx, exec: &Arc<dyn GateExec>) -> Result<Said, GateError> {
        let (project, worker, dir, ids) = (&ctx.settings.project, &self.worker, &self.dir, &self.ids);
        let _kept = exec.keep(worker);
        let site = Site { exec: exec.as_ref(), cancel: &ctx.shutdown, worker, dir, ids };
        async {
            self.made.get_or_try_init(|| site.checkout(project, &self.main)).await?;
            let last = ctx.store.task(&self.before.task).await?;
            let came = last.as_ref().and_then(came_of);
            let pages = match &self.of {
                Of::Page(page) => vec![page.path.clone()],
                Of::Part(_) => Vec::new(),
            };
            let name = self.of.name();
            let looks = !pages.is_empty();
            let question = Question {
                what: format!("the critic on {name}"),
                task: &name,
                asked: self.of.asked(ctx, &self.before.named, came.as_deref(), &self.since).await,
                worker,
                cwd: dir,
                exec_prefix: ids.clone(),
                session: 1,
                pages,
                can_look: looks,
                must_see: looks,
                web: false,
                standards: ctx.settings.standards.clone(),
                budget: if looks { PAGE_BUDGET } else { BUDGET },
                asker: None,
            };
            Ok(match judge(ctx, exec, question, &ctx.shutdown).await {
                Audit::SendBack(says) => Said::Faults(says),
                Audit::Approve => Said::Faults(Vec::new()),
                Audit::Stopped | Audit::Skipped(_) | Audit::Unavailable(_) | Audit::WorkerGone(_) => Said::Later,
                Audit::NoVerdict(why) => {
                    tracing::info!(part = %name, %why, "the critic gave no verdict");
                    Said::Nothing
                }
            })
        }
        .await
    }
}

#[cfg(test)]
#[path = "critic_tests.rs"]
mod tests;
