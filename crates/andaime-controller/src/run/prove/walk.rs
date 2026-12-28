//! The walk: the machine opens the finished pages itself, as main has them, and has what it
//! measures there repaired.
//!
//! An agent looks at the pages its own change shows on. Two changes that are right alone can be
//! wrong together, and a fault that got past both its builder and the auditor stays until somebody
//! happens to open that page. So once in a while, when main has moved, the pages that agents opened
//! lately are opened again in a checkout of main, and what is wrong with them becomes one task. No
//! model is asked: `look` measures, as it does for an agent.

use super::round::Site;
use crate::git::MAIN;
use crate::run::done::{is_done, short};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, GateExec};
use crate::run::shown::{self, Tour};
use crate::run::{Cluster, RunCtx, repo, wait_while_paused};
use andaime_agent::Role;
use andaime_core::ToolOutput;
use andaime_store::{NewTask, StoreError, TaskData, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

/// How often it asks itself whether to go.
const ASKS: Duration = Duration::from_secs(60);
/// Main moves often; its pages are opened again at most this often.
const EVERY_MS: i64 = 30 * 60_000;
/// The most pages opened.
const PAGES: usize = 24;
/// So many pages a call: at two widths each, that is as much as one call shows.
const AT_ONCE: usize = 4;
const PHONE: u32 = 375;
/// A phone and a desktop.
const WIDTHS: [u32; 2] = [PHONE, 1440];
/// A call gets this long, its build included.
const LOOK_TIMEOUT: Duration = Duration::from_secs(420);
/// So many tasks for the same fault. What still stands then is meant to be so, or beyond an agent.
const TELLS: u32 = 2;
/// The most faults in one task, those on the most pages first.
const NAMED: usize = 12;
/// The most dead links that the other parts of the product are asked for.
const LINKS: usize = 8;
/// So many of one kind come first: nine pages nobody translated leave room for a button that is cut off.
const OF_A_KIND: usize = 4;
/// The most places named for one fault.
const PLACES: usize = 6;
/// A way to the pages that showed nothing on main is left out for so long: what it needs may land.
const FAILS_FOR_MS: i64 = 6 * 60 * 60_000;
/// The most faults it remembers having told.
const REMEMBERED: usize = 400;
/// What a page that a server of the project shows can have only because nothing else of the project
/// runs beside it. The outcomes' tests try the whole product.
const ALONE: [&str; 4] = ["sign_in", "still_loading", "failed_request", "console_error"];
/// Who made its tasks.
const FOR_PAGES: &str = andaime_store::FOR_PAGES;

/// What it remembers over a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Memory {
    /// Where main was when its pages were opened last, and when that was.
    main: String,
    at: i64,
    /// The worker and the checkout of a walk that did not end yet.
    place: Option<(String, String)>,
    /// How many walks it made.
    walks: usize,
    /// How many tasks each fault was in.
    told: BTreeMap<String, u32>,
    /// The ways that showed nothing, and when.
    failed: Vec<(Map<String, Value>, i64)>,
}

/// A fault, and where it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fault {
    kind: String,
    says: String,
    places: Vec<String>,
    /// The page a dead link leads to.
    to: Option<String>,
    /// The tour it was seen on first.
    tour: usize,
}

impl Fault {
    /// What makes it the same fault at another width and the next time: its words without the
    /// numbers, which move with everything around it.
    fn key(&self) -> String {
        key(&self.says)
    }
}

fn key(says: &str) -> String {
    says.chars().filter(|c| !c.is_ascii_digit()).take(300).collect()
}

/// Opens the finished pages of a run now and then, until the run ends.
pub async fn run_walker(ctx: RunCtx, exec: Arc<dyn GateExec>) {
    let mut events = ctx.events.subscribe();
    let walker = Walker { ctx, exec };
    loop {
        if is_done(&walker.ctx).await || !wait_while_paused(&walker.ctx, &mut events).await {
            return;
        }
        match walker.go().await {
            Ok(()) | Err(GateError::Stopped) => {}
            Err(error) => tracing::warn!(%error, "the finished pages could not be opened"),
        }
        tokio::select! {
            () = walker.ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(ASKS) => {}
        }
    }
}

/// The workers that can show a page, the least busy first.
pub(super) fn who_shows(ctx: &RunCtx, exec: &dyn GateExec) -> Vec<String> {
    let away = &ctx.settings.exclude_workers;
    let can = |w: &String| !away.contains(w) && exec.worker_info(w).is_some_and(|i| i.look && !i.strained && !i.leaves);
    let load = |w: &String| exec.worker_capacity(w).map_or(0, |c| c.running * 100 / c.capacity.max(1));
    let mut workers: Vec<String> = exec.workers().into_iter().filter(can).collect();
    workers.sort_by_cached_key(|w| (load(w), w.clone()));
    workers
}

pub(super) struct Walker {
    pub ctx: RunCtx,
    pub exec: Arc<dyn GateExec>,
}

impl Walker {
    fn key(&self) -> String {
        format!("walk.{}", self.ctx.run_id)
    }

    async fn keep(&self, memory: &Memory) -> Result<(), StoreError> {
        let text = serde_json::to_string(memory).map_err(|_| StoreError::Encode("what a walk remembers"))?;
        self.ctx.store.set_meta(&self.key(), &text).await
    }

    /// Walks, if it is time to and the last walk's task is done.
    pub(super) async fn go(&self) -> Result<(), GateError> {
        let ctx = &self.ctx;
        if !ctx.settings.pages.watched() {
            return Ok(());
        }
        let text = ctx.store.meta(&self.key()).await?;
        let mut memory: Memory = text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        if let Some((worker, dir)) = memory.place.take() {
            // The controller stopped in the middle of it: that walk starts over.
            enqueue_dir_clean(ctx, &worker, &dir).await?;
            self.keep(&memory).await?;
        }
        let now = now_ms();
        if now.saturating_sub(memory.at) < EVERY_MS {
            return Ok(());
        }
        let Some(main) = ctx.repos.rev(&ctx.settings.project, MAIN).await? else { return Ok(()) };
        if main == memory.main || ctx.store.open_tasks(ctx.run_id).await?.iter().any(|t| t.data.created_by == FOR_PAGES)
        {
            return Ok(());
        }
        memory.failed.retain(|(_, at)| now.saturating_sub(*at) < FAILS_FOR_MS);
        let without: Vec<Map<String, Value>> = memory.failed.iter().map(|(how, _)| how.clone()).collect();
        let tours = shown::tours(ctx, PAGES, memory.walks, &without).await;
        if tours.is_empty() {
            // No page was opened yet, or the project has none: that is asked again later.
            memory.at = now;
            return Ok(self.keep(&memory).await?);
        }
        let Some(worker) = who_shows(ctx, self.exec.as_ref()).into_iter().next() else { return Ok(()) };
        let _kept = self.exec.keep(&worker);
        let ulid = repo::new_ulid();
        let dir = repo::settle_dir(&ctx.settings.project, ctx.run_id, 0, &ulid);
        // One that fails is not tried again at once.
        memory.at = now;
        memory.place = Some((worker.clone(), dir.clone()));
        self.keep(&memory).await?;
        let ids = format!("walk.{}.{ulid}", ctx.run_id);
        let site = Site { exec: self.exec.as_ref(), cancel: &ctx.shutdown, worker: &worker, dir: &dir, ids: &ids };
        let mut failed = Vec::new();
        let faults = self.open(&site, &main, &tours, &mut failed).await;
        if matches!(faults, Err(GateError::Stopped)) {
            return Ok(()); // after the restart it starts over
        }
        memory.place = None;
        enqueue_dir_clean(ctx, &worker, &dir).await?;
        if let Ok((_, opened)) = &faults
            && *opened > 0
        {
            // Where nothing at all was shown, it is main that is broken and not the way.
            memory.failed.extend(failed.into_iter().map(|how| (how, now)));
            memory.main.clone_from(&main);
            memory.walks = memory.walks.wrapping_add(1);
        }
        self.keep(&memory).await?;
        let (mut faults, opened) = faults?;
        let found = faults.len();
        faults.retain(|f| memory.told.get(&f.key()).is_none_or(|n| *n < TELLS));
        tracing::info!(commit = %short(&main), opened, found, new = faults.len(), "the finished pages were opened");
        let faults = chosen(faults);
        if faults.is_empty() || !self.ask(&faults, &tours).await? {
            return Ok(());
        }
        for fault in &faults {
            *memory.told.entry(fault.key()).or_insert(0) += 1;
        }
        while memory.told.len() > REMEMBERED {
            memory.told.pop_first();
        }
        self.keep(&memory).await?;
        Ok(())
    }

    /// Opens the pages of `tours` as `main` has them: the faults, and how many pages were shown. `failed`
    /// takes the ways in which nothing was.
    async fn open(
        &self,
        site: &Site<'_>,
        main: &str,
        tours: &[Tour],
        failed: &mut Vec<Map<String, Value>>,
    ) -> Result<(Vec<Fault>, usize), GateError> {
        site.checkout(&self.ctx.settings.project, main).await?;
        let (mut faults, mut opened) = (Vec::new(), 0);
        for (n, tour) in tours.iter().enumerate() {
            for (m, pages) in tour.pages.chunks(AT_ONCE).enumerate() {
                let out =
                    site.ask(&format!("look{n}.{m}"), "look", tour.look(pages, &WIDTHS, m == 0), LOOK_TIMEOUT).await?;
                if out.is_error {
                    // Pages agents opened on a branch, or a way that main does not have.
                    let why = repo::first_line(&out.content);
                    tracing::info!(pages = pages.join(" "), %why, "pages of main were not shown");
                    if m == 0 {
                        failed.push(tour.how.clone());
                        break;
                    }
                    continue;
                }
                opened += pages.len();
                note(&mut faults, &out, n, tour.how.contains_key("start"));
            }
        }
        self.keep_dead(site, tours, &mut faults).await?;
        // What shows on the most pages comes first: it is one fault in what they share.
        faults.sort_by_key(|f: &Fault| std::cmp::Reverse(f.places.len()));
        Ok((faults, opened))
    }

    /// Takes out of `faults` the links to pages that another part of the product has: a tour shows one
    /// part alone, such as the site without the app that its "Sign in" leads to.
    async fn keep_dead(&self, site: &Site<'_>, tours: &[Tour], faults: &mut Vec<Fault>) -> Result<(), GateError> {
        for (n, tour) in tours.iter().enumerate() {
            let mut to: Vec<String> = faults.iter().filter(|f| f.tour != n).filter_map(|f| f.to.clone()).collect();
            to.sort_unstable();
            to.dedup();
            to.truncate(LINKS);
            if to.is_empty() {
                continue;
            }
            let look = tour.look(&to, &[PHONE], false);
            let out = site.ask(&format!("links{n}"), "look", look, LOOK_TIMEOUT).await?;
            let opened: Vec<&str> = out
                .metadata
                .get("opened")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            faults.retain(|f| f.tour == n || !f.to.as_deref().is_some_and(|to| opened.contains(&to)));
        }
        Ok(())
    }

    /// Adds the task that repairs `faults`. `false`: it could not be added, or nobody could do it.
    async fn ask(&self, faults: &[Fault], tours: &[Tour]) -> Result<bool, StoreError> {
        let ctx = &self.ctx;
        let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
        let Some(cluster) = ctx.settings.clusters.iter().find(builds) else { return Ok(false) };
        let things = if faults.len() == 1 { "one thing".to_owned() } else { format!("{} things", faults.len()) };
        let task = NewTask {
            key: "pages".into(),
            cluster: cluster.id.clone(),
            title: format!("Repair {things} a visitor sees on the finished pages"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                description: told(faults, tours),
                files: ctx.settings.pages.patterns().to_vec(),
                lease_mode: ctx.settings.lease_policy.mode(),
                created_by: FOR_PAGES.into(),
                ..TaskData::default()
            },
        };
        super::add_task(ctx, task).await
    }
}

/// Adds what a look of the tour `tour` found to `faults`. `served`: a server of the project showed the
/// pages.
fn note(faults: &mut Vec<Fault>, out: &ToolOutput, tour: usize, served: bool) {
    for found in out.metadata.get("found").and_then(Value::as_array).into_iter().flatten() {
        let field = |name: &str| found.get(name).and_then(Value::as_str).unwrap_or_default();
        let (says, place) = (field("says"), format!("{} at {}", field("page"), field("at")));
        if says.is_empty() || (served && ALONE.contains(&field("kind"))) {
            continue;
        }
        let same = key(says);
        match faults.iter_mut().find(|f| f.key() == same) {
            Some(fault) if fault.places.contains(&place) => {}
            Some(fault) => fault.places.push(place),
            None => {
                let to = found.get("to").and_then(Value::as_str).map(str::to_owned);
                let (kind, says) = (field("kind").to_owned(), says.to_owned());
                faults.push(Fault { kind, says, places: vec![place], to, tour });
            }
        }
    }
}

/// The faults one task names, each kind with its share before any has more.
fn chosen(faults: Vec<Fault>) -> Vec<Fault> {
    let mut of: BTreeMap<String, usize> = BTreeMap::new();
    let (mut first, rest): (Vec<_>, Vec<_>) = faults.into_iter().partition(|f| {
        let n = of.entry(f.kind.clone()).or_default();
        *n += 1;
        *n <= OF_A_KIND
    });
    first.extend(rest);
    first.truncate(NAMED);
    first
}

/// What the builder is told.
fn told(faults: &[Fault], tours: &[Tour]) -> String {
    let mut s = "The machine built main, opened its pages in a browser and measured what follows. Every visitor sees \
                 it now, on pages that were finished one by one.\n"
        .to_owned();
    for (n, fault) in faults.iter().enumerate() {
        let places = fault.places.iter().take(PLACES).map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ");
        let more = match fault.places.len().saturating_sub(PLACES) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        let _ = write!(s, "\n{}. {}\n   Seen on {places}{more}.\n", n + 1, fault.says);
    }
    let named = |tour: &&Tour| {
        faults.iter().flat_map(|f| &f.places).any(|p| tour.pages.iter().any(|t| p.starts_with(&format!("{t} at "))))
    };
    s.push_str("\nCall `look` like this to see them:\n\n");
    for tour in tours.iter().filter(named) {
        let pages: Vec<String> = tour.pages.iter().take(AT_ONCE).cloned().collect();
        let _ = writeln!(s, "- `{}`", tour.look(&pages, &WIDTHS, true));
    }
    s.push_str(
        "\nFind the cause of each before you change anything: what shows on several pages comes from what they share, a \
         header, a component or a base style, and is repaired there once. Then open every page named here again, at each \
         of its widths, and look at the whole of it as a visitor would: a repair that leaves the page crooked is none. \
         If something named here is right as it is, leave it and say why in your report.",
    );
    s
}

impl Tour {
    /// The call that shows `pages`. `build`: the product was not built in this checkout yet.
    fn look(&self, pages: &[String], widths: &[u32], build: bool) -> Value {
        let mut input = self.how.clone();
        if !build && input.contains_key("root") {
            input.remove("build");
        }
        input.insert("pages".into(), json!(pages));
        input.insert("widths".into(), json!(widths));
        Value::Object(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testing::enroll_as;
    use crate::run::gate::{ExecCall, GateWorker};
    use crate::run::plan::testkit::Kit;
    use crate::run::tools::testgit::TestGit;
    use andaime_store::{NewExec, TaskRow, TaskState};
    use async_trait::async_trait;
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    fn fault(says: &str, places: &[&str]) -> Fault {
        let places = places.iter().map(|p| (*p).to_owned()).collect();
        Fault { kind: "x".into(), says: says.into(), places, to: None, tour: 0 }
    }

    #[test]
    fn no_kind_of_fault_takes_the_room_of_the_others() {
        let mut faults: Vec<Fault> = (0..20).map(|n| fault(&format!("page {n} is in English"), &["/"])).collect();
        faults.push(Fault { kind: "cut_text".into(), ..fault("the button is cut off", &["/"]) });
        let says: Vec<String> = chosen(faults).into_iter().map(|f| f.says).collect();
        assert_eq!(
            (says.len(), says[3].as_str(), says[4].as_str()),
            (NAMED, "page 3 is in English", "the button is cut off")
        );
        assert_eq!(says[5], "page 4 is in English", "what is left over fills the room");
    }

    #[test]
    fn a_fault_on_several_pages_is_one_fault() {
        let mut faults = Vec::new();
        let found = |page: &str, says: &str| json!({"page": page, "at": "1440 px, light", "kind": "x", "says": says});
        for found in [vec![found("/", "cut"), found("/a", "cut"), found("/a", "pale")], vec![found("/", "cut")]] {
            note(&mut faults, &ToolOutput::ok("seen").with_metadata(json!({"found": found})), 0, true);
        }
        let phone = json!({"found": [{"page": "/a", "at": "375 px, light", "kind": "x", "says": "9 px too wide"},
                                     {"page": "/a", "at": "1440 px, light", "kind": "x", "says": "80 px too wide"}]});
        let mut twice = Vec::new();
        note(&mut twice, &ToolOutput::ok("seen").with_metadata(phone), 0, true);
        assert_eq!(twice, [fault("9 px too wide", &["/a at 375 px, light", "/a at 1440 px, light"])]);
        note(&mut faults, &ToolOutput::ok("an older worker names none"), 0, true);
        let alone = json!({"found": [{"page": "/", "at": "x", "kind": "failed_request", "says": "no answer"}]});
        note(&mut faults, &ToolOutput::ok("seen").with_metadata(alone.clone()), 0, true);
        let at = ["/ at 1440 px, light", "/a at 1440 px, light"];
        assert_eq!(faults, [fault("cut", &at), fault("pale", &at[1..])]);
        note(&mut faults, &ToolOutput::ok("seen").with_metadata(alone), 0, false);
        assert_eq!(faults.len(), 3, "a site of files needs nothing else to run");
        assert_eq!(fault("`a` is 12 px too wide", &[]).key(), fault("`a` is 9 px too wide", &[]).key());
    }

    #[test]
    fn the_task_names_each_fault_once_and_only_the_ways_to_them() {
        let tour = |start: &str, pages: &[&str]| Tour {
            how: json!({"build": "make", "root": start}).as_object().unwrap().clone(),
            pages: pages.iter().map(|p| (*p).to_owned()).collect(),
        };
        let tours = [tour("site", &["/", "/a"]), tour("panel", &["/users"])];
        let places: Vec<String> = (0..8).map(|n| format!("/a at {n} px, light")).collect();
        let places: Vec<&str> = places.iter().map(String::as_str).collect();
        let text = told(&[fault("The button is cut off", &places)], &tours);
        assert!(text.contains("1. The button is cut off\n   Seen on `/a at 0 px, light`"), "{text}");
        assert!(text.contains("and 2 more.") && text.contains(r#""root":"site""#), "{text}");
        assert!(!text.contains("panel"), "nothing is wrong there: {text}");
        assert_eq!(tours[0].look(&["/".into()], &WIDTHS, false).get("build"), None, "it is built once");
        assert_eq!(tours[0].look(&["/".into()], &WIDTHS, true)["widths"], json!([375, 1440]));
    }

    /// A worker that shows pages: it finds what `found` says and keeps what it was asked.
    #[derive(Default)]
    struct Shows {
        found: Mutex<Vec<Value>>,
        asked: Mutex<Vec<Value>>,
        /// The product cannot be built.
        unbuilt: Mutex<bool>,
        /// The pages it has.
        opened: Vec<&'static str>,
        /// A program that it does not have.
        without: Option<&'static str>,
    }

    #[async_trait]
    impl GateExec for Shows {
        fn workers(&self) -> Vec<String> {
            vec!["blind".into(), "w-1".into()]
        }

        fn worker_info(&self, worker: &str) -> Option<GateWorker> {
            Some(GateWorker { look: worker == "w-1", ..GateWorker::default() })
        }

        async fn exec(&self, call: ExecCall, _: &CancellationToken) -> Result<ToolOutput, GateError> {
            assert_eq!(call.worker, "w-1");
            if call.tool == "repo" {
                return Ok(ToolOutput::ok(json!({"head": call.input["commit"], "clean": true}).to_string()));
            }
            assert_eq!(call.tool, "look");
            let missing = self.without.is_some_and(|name| call.input["start"] == name);
            self.asked.lock().unwrap().push(call.input);
            if *self.unbuilt.lock().unwrap() || missing {
                return Ok(ToolOutput::error("The build failed"));
            }
            let found = self.found.lock().unwrap().clone();
            Ok(ToolOutput::ok("seen").with_metadata(json!({"looked": true, "found": found, "opened": self.opened})))
        }
    }

    impl Shows {
        fn asked(&self) -> Vec<Value> {
            std::mem::take(&mut *self.asked.lock().unwrap())
        }
    }

    /// Seen live: pages that somebody had opened on a branch were asked for in the same way for hours, on a main
    /// that had no such program, and nobody opened them.
    #[tokio::test]
    async fn a_page_that_main_does_not_show_in_one_way_is_opened_in_another_the_next_time() {
        let kit = Kit::new().await;
        let git = TestGit::new(&kit).await;
        let shows = Arc::new(Shows { without: Some("branch.py"), ..Shows::default() });
        let walker = Walker { ctx: kit.ctx.clone(), exec: Arc::clone(&shows) as Arc<dyn GateExec> };
        kit.add_agent("builder-01").await;
        let worker = enroll_as(&kit.ctx.store, "w-1").await;
        let look = |start: &str, page: &str| json!({"start": start, "port": 1, "pages": [page]});
        let looks =
            [look("web.py", "/"), look("web.py", "/users"), look("branch.py", "/users"), look("branch.py", "/users")];
        for (n, input) in looks.into_iter().enumerate() {
            let id = format!("builder-01.1.1.{n}");
            let new = NewExec {
                id: Some(id.clone()),
                worker_id: worker.clone(),
                tool: "look".into(),
                input,
                cwd: Some("agents/builder-01/T-1".into()),
                timeout_secs: 1,
                requested_by: "builder-01".into(),
            };
            kit.ctx.store.create_exec(new).await.unwrap();
            let seen = ToolOutput::ok("seen").with_metadata(json!({"looked": true}));
            kit.ctx.store.finish_exec(&id, &seen, 1).await.unwrap();
        }
        let starts = |asked: Vec<Value>| {
            let mut starts: Vec<String> = asked.iter().map(|a| format!("{} {}", a["start"], a["pages"])).collect();
            starts.sort();
            starts
        };
        walker.go().await.unwrap();
        assert_eq!(starts(shows.asked()), [r#""branch.py" ["/users"]"#, r#""web.py" ["/"]"#]);
        later(&walker).await;
        git.land("src/b.rs", "b = 1\n").await;
        walker.go().await.unwrap();
        let pages = starts(shows.asked()).concat();
        assert!(!pages.contains("branch.py") && pages.contains("/users"), "{pages}");
    }

    /// Lets the half hour pass that has to lie between two walks.
    async fn later(walker: &Walker) {
        let text = walker.ctx.store.meta(&walker.key()).await.unwrap().unwrap();
        let memory: Memory = serde_json::from_str(&text).unwrap();
        walker.keep(&Memory { at: 0, ..memory }).await.unwrap();
    }

    async fn tasks(walker: &Walker) -> Vec<TaskRow> {
        let mut tasks = walker.ctx.store.tasks(walker.ctx.run_id).await.unwrap();
        tasks.retain(|t| t.data.created_by == FOR_PAGES);
        tasks
    }

    #[tokio::test]
    async fn a_link_to_another_part_of_the_product_is_not_dead() {
        let kit = Kit::new().await;
        let shows = Arc::new(Shows { opened: vec!["/login"], ..Shows::default() });
        let walker = Walker { ctx: kit.ctx.clone(), exec: Arc::clone(&shows) as Arc<dyn GateExec> };
        let site = Site { exec: shows.as_ref(), cancel: &kit.ctx.shutdown, worker: "w-1", dir: "d", ids: "walk" };
        let tour = |root: &str| Tour { how: json!({"root": root}).as_object().unwrap().clone(), pages: Vec::new() };
        let dead = |says: &str, to: &str| Fault { to: Some(to.into()), ..fault(says, &["/ at 375 px, light"]) };
        let mut faults = vec![dead("Sign in", "/login"), dead("Old", "/gone"), fault("pale", &["/ at 375 px, light"])];
        walker.keep_dead(&site, &[tour("site")], &mut faults).await.unwrap();
        assert!(shows.asked().is_empty(), "there is no other part");
        walker.keep_dead(&site, &[tour("site"), tour("panel")], &mut faults).await.unwrap();
        assert_eq!(shows.asked(), [json!({"root": "panel", "pages": ["/gone", "/login"], "widths": [375]})]);
        assert_eq!(faults.iter().map(|f| f.says.as_str()).collect::<Vec<_>>(), ["Old", "pale"]);
    }

    #[tokio::test]
    async fn what_is_wrong_with_the_finished_pages_becomes_one_task_at_a_time() {
        let kit = Kit::new().await;
        let git = TestGit::new(&kit).await;
        let shows = Arc::new(Shows::default());
        let walker = Walker { ctx: kit.ctx.clone(), exec: Arc::clone(&shows) as Arc<dyn GateExec> };
        walker.go().await.unwrap();
        assert!(shows.asked().is_empty(), "nobody opened a page of this project yet");
        later(&walker).await;

        // An agent looked at five pages of its branch.
        kit.add_agent("builder-01").await;
        let input = json!({"build": "make", "root": "dist", "pages": ["/", "/a", "/b", "/c", "/d"], "widths": [800]});
        let new = NewExec {
            id: Some("builder-01.1.1.0".into()),
            worker_id: enroll_as(&kit.ctx.store, "w-1").await,
            tool: "look".into(),
            input,
            cwd: Some("agents/builder-01/T-1".into()),
            timeout_secs: 1,
            requested_by: "builder-01".into(),
        };
        kit.ctx.store.create_exec(new).await.unwrap();
        let seen = ToolOutput::ok("seen").with_metadata(json!({"looked": true}));
        kit.ctx.store.finish_exec("builder-01.1.1.0", &seen, 1).await.unwrap();

        *shows.found.lock().unwrap() =
            vec![json!({"page": "/", "at": "1440 px, light", "kind": "cut_text", "says": "The button is cut off"})];
        walker.go().await.unwrap();
        let asked = shows.asked();
        assert_eq!(asked.len(), 2, "four pages a call: {asked:?}");
        assert_eq!((&asked[0]["build"], asked[1].get("build")), (&json!("make"), None), "it is built once");
        assert_eq!(asked[1], json!({"root": "dist", "pages": ["/d"], "widths": [375, 1440]}));
        let first = tasks(&walker).await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].title, "Repair one thing a visitor sees on the finished pages");
        assert!(first[0].data.description.contains("1. The button is cut off\n   Seen on `/ at 1440 px, light`."));

        // Main did not move; then it did, but the task is still open; then too little time passed.
        later(&walker).await;
        walker.go().await.unwrap();
        git.land("src/b.rs", "b = 1\n").await;
        walker.go().await.unwrap();
        kit.ctx.store.set_task_state(&first[0].id, TaskState::Merged, None).await.unwrap();
        let text = walker.ctx.store.meta(&walker.key()).await.unwrap().unwrap();
        walker.keep(&Memory { at: now_ms(), ..serde_json::from_str(&text).unwrap() }).await.unwrap();
        walker.go().await.unwrap();
        assert!(shows.asked().is_empty());

        // The repair did not help: once more, and then never again for the same fault.
        for (n, all) in [(1, 2), (2, 2)] {
            later(&walker).await;
            git.land("src/b.rs", &format!("b = {}\n", n + 1)).await;
            walker.go().await.unwrap();
            let tasks = tasks(&walker).await;
            assert_eq!(tasks.len(), all, "after walk {n}");
            for task in tasks {
                kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
            }
        }
        shows.asked();

        // A main that cannot be shown is opened again after a while, without a new commit.
        *shows.unbuilt.lock().unwrap() = true;
        git.land("src/b.rs", "b = 9\n").await;
        for _ in 0..2 {
            later(&walker).await;
            walker.go().await.unwrap();
            assert_eq!(shows.asked().len(), 1, "the rest needs the same build");
        }
        assert_eq!(tasks(&walker).await.len(), 2);
    }
}
