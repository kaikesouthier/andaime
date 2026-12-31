//! What the owner is asked about, when, and what comes of their answer.

use super::super::loop_tests::Loop;
use super::super::{Tally, all_work, shown as list_shown};
use super::names::{documents, is_called, named};
use super::*;
use crate::hub::testing::enroll_as;
use andaime_core::{Picture, ToolOutput};
use andaime_store::{CardAnswer, NewExec, OutcomeStep};
use serde_json::json;
use std::sync::atomic::{AtomicU32, Ordering};

const DAY: i64 = 24 * 3_600_000;

/// A project in which A works and L is the owner's to judge.
struct World {
    l: Loop,
    yours: Yours,
    worker: String,
    calls: AtomicU32,
}

fn look_of(needs: &[&str], says: &str, steps: &[&str]) -> OutcomeData {
    let step = |says: &&str| OutcomeStep { says: (*says).into(), ..OutcomeStep::default() };
    OutcomeData {
        says: says.into(),
        kind: "approval".into(),
        needs: needs.iter().map(|n| (*n).to_owned()).collect(),
        steps: steps.iter().map(step).collect(),
        ..OutcomeData::default()
    }
}

fn pages_look() -> OutcomeData {
    look_of(&["A"], "The pages look finished", &["the home page", "the prices"])
}

impl World {
    async fn new(look: OutcomeData) -> Self {
        let l = Loop::new(&["A"]).await;
        let store = &l.kit.ctx.store;
        store.put_outcome("demo", "L", 9, look).await.unwrap();
        let worker = enroll_as(store, "w-1").await;
        l.kit.add_agent("builder-01").await;
        let exec = Arc::clone(&l.bench) as Arc<dyn GateExec>;
        let yours = Yours { ctx: l.kit.ctx.clone(), exec, shots: Shots::default() };
        Self { l, yours, worker, calls: AtomicU32::new(0) }
    }

    /// The product has the pages `/`, `/pricing` and `/blog`, and A works.
    async fn finished(look: OutcomeData) -> Self {
        let mut w = Self::new(look).await;
        w.seen("builder-01", "agents/builder-01/T-1", &["/", "/pricing", "/blog"]).await;
        w.of_main(&["/blog", "/pricing", "/"]).await;
        w.works().await;
        w
    }

    async fn works(&mut self) {
        *self.l.bench.green.lock().unwrap() = 3;
        self.l.look().await;
    }

    async fn seen(&self, by: &str, cwd: &str, pages: &[&str]) {
        let id = format!("{by}.{}", self.calls.fetch_add(1, Ordering::Relaxed));
        let new = NewExec {
            id: Some(id.clone()),
            worker_id: self.worker.clone(),
            tool: "look".into(),
            input: json!({"build": "make", "root": "dist", "pages": pages, "widths": [375, 1440]}),
            cwd: Some(cwd.into()),
            timeout_secs: 1,
            requested_by: by.into(),
        };
        let picture = |label: String| Picture { label, file: Some("f.jpg".into()), ..Picture::default() };
        let shown = |page: &&str| [375, 1440].map(|w| picture(format!("1. {page} at {w} px, light")));
        let out = ToolOutput { images: pages.iter().flat_map(shown).collect(), ..ToolOutput::ok("seen") };
        let store = &self.l.kit.ctx.store;
        store.create_exec(new).await.unwrap();
        store.finish_exec(&id, &out.with_metadata(json!({"looked": true})), 1).await.unwrap();
    }

    /// Main is seen with these pages.
    async fn of_main(&self, pages: &[&str]) {
        self.seen("gate", &format!("gate-main/demo/{}.0.a", self.l.kit.ctx.run_id), pages).await;
    }

    /// The critic has nothing more to say about these parts.
    async fn judged(&self, parts: &[&str]) {
        let parts: BTreeMap<&str, _> = parts.iter().map(|p| (*p, json!({"over": true}))).collect();
        let ctx = &self.l.kit.ctx;
        ctx.store.set_meta(&format!("critic.{}", ctx.run_id), &json!({"parts": parts}).to_string()).await.unwrap();
    }

    async fn go(&mut self, now: i64) {
        self.yours.shots = Shots::default(); // it reads the pictures anew
        self.yours.go(now).await.unwrap();
    }

    async fn cards(&self) -> Vec<CardRow> {
        self.l.kit.ctx.store.open_cards(self.l.kit.ctx.run_id).await.unwrap()
    }

    async fn tasks(&self) -> Vec<TaskRow> {
        self.l.kit.ctx.store.outcome_tasks(self.l.kit.ctx.run_id, "L").await.unwrap()
    }

    async fn stands(&self) -> Result<String, String> {
        let main = self.l.git.rev("main").unwrap();
        all_work(&self.l.kit.ctx, &main).await.unwrap().unwrap().map(|tally| tally.to_string())
    }

    /// The owner answers the card that is open.
    async fn answers(&self, option: &str) {
        let answer = CardAnswer {
            option,
            answered_by: Some("owner"),
            answered_by_name: "owner",
            answered_role: "owner",
            answered_via: "panel",
        };
        let card = self.cards().await.remove(0).id;
        assert!(self.l.kit.ctx.store.answer_card_as(card, answer).await.unwrap());
    }
}

#[tokio::test]
async fn the_owner_is_asked_once_when_it_is_there_and_the_critic_is_through_with_its_pages() {
    let mut w = World::new(pages_look()).await;
    let now = now_ms();
    w.go(now + 2 * DAY).await;
    assert!(w.cards().await.is_empty(), "what it needs does not work yet");
    let mut w = World::finished(pages_look()).await;
    w.go(now).await;
    w.judged(&["/"]).await;
    w.go(now).await;
    assert!(w.cards().await.is_empty(), "the critic did not see the prices yet");
    assert_eq!(w.stands().await, Err("L".into()), "nobody asked the owner yet");

    w.judged(&["/", "/pricing"]).await;
    for _ in 0..3 {
        w.go(now).await;
    }
    let cards = w.cards().await;
    assert_eq!((cards.len(), cards[0].title.as_str()), (1, "Have a look: The pages look finished"));
    assert_eq!((cards[0].details.as_str(), cards[0].waiting.as_str()), ("1. the home page\n2. the prices", ""));
    let options: Vec<String> = card_options(&cards[0]).into_iter().map(|o| o.label).collect();
    assert_eq!((options, asked_by(&cards[0])), (vec!["Looks good".into(), "Change this".into()], Some("L".into())));
    assert_eq!(w.stands().await.unwrap(), "1 of 2 outcomes work, 1 waits for your look", "nothing waits for them");

    let list = list_shown::shown(&w.l.kit.ctx.store, "demo", w.l.kit.ctx.run_id).await.unwrap().unwrap();
    assert_eq!((list.works, list.looks, list.total, list.resting), (1, 1, 2, true));
    assert!(list.list[1].look && !list.list[1].asks, "it has a card of its own");
}

#[tokio::test]
async fn after_a_day_the_owner_is_asked_though_the_critic_has_more_to_say() {
    // The machine keeps such an outcome as waiting; one the owner wrote is active.
    for state in [OutcomeState::Waits, OutcomeState::Active] {
        let mut w = World::finished(pages_look()).await;
        w.l.kit.ctx.store.set_outcome_state("demo", "L", state, "").await.unwrap();
        assert_eq!(w.l.row("L").await.state, state);
        let now = now_ms();
        w.go(now).await;
        w.go(now + DAY - 1).await;
        assert!(w.cards().await.is_empty());
        w.go(now + DAY).await;
        assert_eq!(w.cards().await.len(), 1);
    }
}

#[tokio::test]
async fn a_yes_stands_until_the_words_change() {
    let mut w = World::finished(pages_look()).await;
    w.judged(&["/", "/pricing"]).await;
    let now = now_ms();
    w.go(now).await;
    w.answers("a").await;
    assert!(good(&w.l.kit.ctx, "L").await.unwrap());
    assert_eq!(w.l.row("L").await.data.look.yes, w.l.git.rev("main"));
    assert_eq!(w.stands().await.unwrap(), "all 2 outcomes work");
    w.l.git.land("src/b.rs", "x = 2\n").await;
    w.of_main(&["/", "/pricing"]).await;
    w.go(now + 3 * DAY).await;
    assert!(w.cards().await.is_empty(), "new pictures undo no yes");
    assert_eq!(w.stands().await, Err("A".into()), "a test has to be run on the new main, a yes has not");

    let other = look_of(&["A"], "The pages look finished", &["the home page", "the blog"]);
    w.l.kit.ctx.store.put_outcome("demo", "L", 9, other).await.unwrap();
    assert_eq!(w.stands().await, Err("A, L".into()));
    w.judged(&["/", "/blog"]).await;
    w.go(now + 3 * DAY).await;
    assert_eq!(w.cards().await[0].details, "1. the home page\n2. the blog");

    // Its words change while the card is open: it asked about something else.
    w.l.kit.ctx.store.put_outcome("demo", "L", 9, pages_look()).await.unwrap();
    w.judged(&[]).await;
    w.go(now + 3 * DAY).await;
    assert!(w.cards().await.is_empty());
    w.l.kit.ctx.store.set_outcome_state("demo", "L", OutcomeState::Retired, "").await.unwrap();
    assert!(!good(&w.l.kit.ctx, "L").await.unwrap(), "nobody asks for it any more");
}

#[tokio::test]
async fn a_new_run_asks_again_what_the_one_before_was_not_told() {
    let mut w = World::finished(pages_look()).await;
    let asked = OwnerLook { asked: 1, ..OwnerLook::default() };
    w.l.kit.ctx.store.set_owner_look("demo", "L", asked).await.unwrap();
    w.go(now_ms()).await;
    assert_eq!(w.stands().await, Err("L".into()), "this run did not ask yet");
    w.judged(&["/", "/pricing"]).await;
    w.go(now_ms()).await;
    assert_eq!((w.cards().await.len(), w.stands().await.is_ok()), (1, true));
}

#[tokio::test]
async fn a_card_goes_with_its_outcome() {
    let mut w = World::finished(pages_look()).await;
    w.judged(&["/", "/pricing"]).await;
    w.go(now_ms()).await;
    assert_eq!(w.cards().await.len(), 1);
    w.l.kit.ctx.store.set_outcome_state("demo", "L", OutcomeState::Retired, "").await.unwrap();
    w.go(now_ms()).await;
    assert!(w.cards().await.is_empty());
}

#[tokio::test]
async fn what_the_owner_wants_changed_is_work_at_once_and_then_they_are_asked_again() {
    let mut w = World::finished(pages_look()).await;
    w.judged(&["/", "/pricing"]).await;
    let now = now_ms();
    w.go(now).await;
    w.answers("b").await;
    let words = "The blog is too wide.\nMake the prices bigger, and use fewer colours.";
    assert!(change(&w.l.kit.ctx, "L", words).await.unwrap());
    assert_eq!(w.stands().await, Err("L".into()), "the owner waits for it");
    w.go(now).await;
    let tasks = w.tasks().await;
    let of = |t: &TaskRow| (t.title.clone(), t.priority.clone(), t.cluster.clone());
    assert_eq!(
        tasks.iter().map(of).collect::<Vec<_>>(),
        ["/blog", "/pricing"].map(|p| (
            format!("L: change the page {p} as the owner asks"),
            "path".into(),
            "core".into()
        ))
    );
    for task in &tasks {
        assert!(task.data.description.contains("> The blog is too wide.\n> Make the prices bigger"), "{task:?}");
        assert!(task.own_piece() && !task.data.files.is_empty());
    }
    let rest = "about no page in particular is yours too";
    assert!(tasks[0].data.description.contains(rest) && !tasks[1].data.description.contains(rest));

    // The controller stopped after it added them: they are not added twice.
    change(&w.l.kit.ctx, "L", words).await.unwrap();
    w.go(now).await;
    w.go(now + 2 * DAY).await;
    w.l.look().await;
    assert_eq!((w.tasks().await.len(), w.cards().await.len()), (2, 0), "it is on its way");

    let store = w.l.kit.ctx.store.clone();
    for task in &tasks {
        store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }
    w.go(now_ms()).await;
    assert!(w.cards().await.is_empty(), "the pictures are older than the change");
    tokio::time::sleep(Duration::from_millis(5)).await;
    w.of_main(&["/", "/pricing"]).await;
    w.go(now_ms()).await;
    assert_eq!(w.cards().await.len(), 1, "they see what came of it");

    // The second time nothing takes new pictures.
    w.answers("b").await;
    change(&w.l.kit.ctx, "L", "Nicer.").await.unwrap();
    w.go(now_ms()).await;
    let task = w.tasks().await.into_iter().find(|t| t.state.is_open()).unwrap();
    assert_eq!(task.title, "L: change it as the owner asks");
    assert!(task.data.description.contains("They were shown `/`, `/pricing`"), "{}", task.data.description);
    store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    w.go(now_ms()).await;
    assert!(w.cards().await.is_empty());
    w.go(now_ms() + PICTURES_WITHIN_MS).await;
    assert_eq!(w.cards().await.len(), 1);
}

#[tokio::test]
async fn a_change_nobody_gets_done_is_named_when_the_owner_is_asked_again() {
    let mut w = World::finished(pages_look()).await;
    change(&w.l.kit.ctx, "L", "Nicer.").await.unwrap();
    w.go(now_ms()).await;
    let task = w.tasks().await.remove(0);
    w.l.kit.ctx.store.set_task_state(&task.id, TaskState::Paused, None).await.unwrap();
    w.go(now_ms()).await;
    assert!(w.cards().await.is_empty(), "somebody may go on with it");
    w.go(now_ms() + 3 * 3_600_000).await;
    w.go(now_ms() + 3 * 3_600_000).await;
    let line = w.cards().await.remove(0).line;
    assert_eq!(line, "Not done: change it as the owner asks (nobody got on with it).");
}

#[tokio::test]
async fn a_product_without_pages_is_asked_about_with_its_words_alone() {
    let mut w = World::new(look_of(&[], "The report reads well", &["the summary"])).await;
    w.go(now_ms()).await;
    w.go(now_ms() + DAY).await;
    assert!(w.cards().await.is_empty(), "nothing works yet");
    w.works().await;
    w.go(now_ms()).await;
    assert!(w.cards().await.is_empty(), "the critic did not read it yet");
    w.go(now_ms() + DAY).await;
    assert_eq!(w.cards().await[0].details, "1. the summary");
    assert_eq!(w.yours.pages().await.unwrap(), Vec::<String>::new());
    change(&w.l.kit.ctx, "L", "Shorter.").await.unwrap();
    w.go(now_ms()).await;
    let task = w.tasks().await.remove(0);
    assert!(task.data.files.is_empty() && task.data.description.contains("Do all of it. Take them"), "{task:?}");
}

#[tokio::test]
async fn a_document_that_is_not_there_is_written_before_the_owner_is_asked() {
    let look = || look_of(&["A"], "A stranger gets the first report from the README alone", &["They read README.md."]);
    let mut w = World::finished(look()).await;
    w.go(now_ms()).await;
    w.go(now_ms() + DAY).await;
    assert!(w.cards().await.is_empty(), "there is nothing to read yet");
    let task = w.tasks().await.remove(0);
    assert_eq!(
        (task.title.as_str(), task.data.files.as_slice()),
        ("L: write the README", &["README.md".to_owned()][..])
    );
    assert!(task.data.description.contains("- \"They read README.md.\"\n"), "{task:?}");
    assert_eq!(w.tasks().await.len(), 1, "once, however it is called");

    w.l.git.land("README.md", "Run it.\n").await;
    w.l.kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    w.go(now_ms() + DAY).await;
    assert_eq!(w.cards().await.remove(0).line, "It is built. Nothing waits for your answer.");

    // Nobody gets it done: the owner hears that it is missing.
    let mut w = World::finished(look()).await;
    w.go(now_ms()).await;
    let task = w.tasks().await.remove(0);
    w.l.kit.ctx.store.set_task_state(&task.id, TaskState::Replaced, None).await.unwrap();
    w.go(now_ms() + DAY).await;
    w.go(now_ms() + 2 * DAY).await;
    assert!(w.cards().await.remove(0).line.contains("There is no README: nobody got it done."));
    assert_eq!(
        documents(&look_of(&[], "See docs/START.md and the LICENSE.", &["a readme-like page"])),
        ["docs/START.md", "LICENSE"]
    );
    assert!(is_called("docs/README.pt-BR.md", "README") && !is_called("README2.md", "README"));
}

#[tokio::test]
async fn an_answer_is_worked_on_at_once() {
    let w = World::finished(pages_look()).await;
    let ctx = w.l.kit.ctx.clone();
    let looks = tokio::spawn(run_yours(ctx.clone(), Arc::clone(&w.yours.exec)));
    let has = async |key: String| {
        while ctx.store.meta(&key).await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), has(w.yours.key())).await.unwrap();
    change(&ctx, "L", "Nicer.").await.unwrap();
    ctx.emit(RunEvent::Desk);
    let works = async {
        while w.tasks().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), works).await.unwrap();
    looks.abort();
}

#[test]
fn pages_are_found_by_their_address_and_by_the_words_for_them() {
    let pages =
        ["/", "/pricing", "/dashboard/servers", "/dashboard/billing", "/help-center", "/blog"].map(String::from);
    let named = |text: &str| named(text, &pages);
    assert_eq!(named("Home, pricing and dashboard look finished"), pages[..4]);
    assert_eq!(named("The prices, then the landing page"), ["/pricing", "/"]);
    assert_eq!(named("see /blog and `/`."), ["/blog", "/"]);
    // One address, and plain words stay plain: this is no wish about the prices or the home page.
    assert_eq!(named("On the home of (/en/blog/) the prices stand in one line; see `/blog`, too."), ["/blog"]);
    assert_eq!(named("the help center"), ["/help-center"]);
    assert_eq!(named("Servers are hard to read"), ["/dashboard/servers"]);
    assert!(named("the help is wrong / the colours are dull").iter().all(|p| p == "/"));
    assert!(named("everything looks finished").is_empty());

    let shot = |page: &str| Shot { page: page.into(), at: 1, agent: String::new(), task: None, pictures: Vec::new() };
    let shots: Vec<Shot> = ["/blog", "/pricing", "/"].map(shot).into();
    let shown = |data: &OutcomeData| pictures(data, shots.clone()).into_iter().map(|s| s.page).collect::<Vec<_>>();
    assert_eq!(shown(&pages_look()), ["/", "/pricing"]);
    assert_eq!(shown(&look_of(&[], "it looks good", &[])), ["/blog", "/pricing", "/"], "the newest, for none is named");
}

#[test]
fn a_tally_names_what_waits_for_a_look() {
    let says = |works, looks| Tally { works, looks, total: 19 }.to_string();
    assert_eq!(says(19, 0), "all 19 outcomes work");
    assert_eq!(says(17, 2), "17 of 19 outcomes work, 2 wait for your look");
    assert_eq!(says(4, 0), "4 of 19 outcomes work");
}
