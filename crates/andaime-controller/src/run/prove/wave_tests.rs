//! The first wave on a pretend worker: twenty documents at once, their open questions, one plan of all of
//! it, and what follows when the owner says something.

#[path = "wave_tests/begins.rs"]
mod begins;
#[path = "wave_tests/hand_made.rs"]
mod hand_made;
#[path = "wave_tests/joined.rs"]
mod joined;

use super::papers::BESIDE_BUILDING;
use super::state::{STEP_MS, key};
use super::*;
use crate::run::prove::Recipe;
use crate::run::prove::look::Say;
use crate::run::prove::loop_tests::{Loop, Piece, asked_for};
use crate::run::supervisor::{Before, packet};
use andaime_agent::{HostResult, Role};
use andaime_store::{DispatchOutcome, FinishOutcome, LeaseMode, NewTask, TaskData};
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;

const BRIEF: &str = "# Dupes\n\nA tool that finds the same file twice.\nIt runs on Linux.\nIt never deletes \
                     anything.\nIt is fast on a million files.\nIt prints what it found.\n";

fn document(open: &str) -> String {
    format!(
        "# Found\n\nShort.\n\n## Decisions\n\n- **Do it**: it helps. (a page)\n\n## Not found\n\nNone.\n\n## Open questions\n\n{open}\n"
    )
}

/// What code reads in a plan: how the product starts, and two parts for the first slice.
const FORM: &str = "## How it starts\n\n```json\n{\"build\": \"sh ./build.sh\", \"start\": [{\"name\": \"app\", \
                    \"start\": \"sh ./start.sh\", \"ready\": \"true\"}]}\n```\n\n## Parts\n\n### core: \
                    `core/`\n\nIt finds.\n\nFirst slice: it finds two files.\n\n### output: `out/`\n\nFirst slice: \
                    it prints them.\n\n### speed: `speed/`\n\nFirst slice: none\n";

fn plan(owner: &str) -> String {
    format!(
        "# The plan: dupes\n\nA tool.\n\n## Decisions\n\n- One binary.\n\n{FORM}\n## Order\n\n1. Core.\n\n## For the owner\n\n{owner}\n"
    )
}

const ASKS: &str =
    "### Which name does it get?\n\nPeople type it.\n\n- dupes: short and free\n- same: shorter, but taken elsewhere\n";

impl Loop {
    /// A project that was just started with a brief and a wave of at most `most` documents.
    async fn waving(most: u32) -> Self {
        let brief = Brief { text: brief::check(BRIEF).unwrap(), ..Brief::default() };
        let mut l = Self::of_brief(brief).await;
        l.with_wave(most);
        l
    }

    fn with_wave(&mut self, most: u32) {
        let mut settings = (*self.kit.ctx.settings).clone();
        settings.flow.wave_tasks = most;
        self.kit.ctx.settings = Arc::new(settings);
        self.restart();
    }

    async fn state(&self) -> Wave {
        load(&self.kit.ctx.store, "demo").await.unwrap().unwrap()
    }

    async fn change(&self, change: impl FnOnce(&mut Wave)) {
        let mut wave = self.state().await;
        change(&mut wave);
        save(&self.kit.ctx.store, "demo", &wave).await.unwrap();
    }

    async fn doc(&self, file: &str) -> Doc {
        self.state().await.docs.into_iter().find(|d| d.file == file).unwrap()
    }

    /// The open tasks of the wave.
    async fn papers(&self) -> Vec<TaskRow> {
        let mut open = self.kit.ctx.store.open_tasks(self.kit.ctx.run_id).await.unwrap();
        open.retain(TaskRow::plans);
        open
    }

    /// Has the agent of `task` write `text` and finish.
    async fn writes(&self, task: &TaskRow, exec: &str, text: &str) -> HostResult {
        self.writes_all(task, exec, &[(&task.data.files[0], text)]).await
    }

    async fn writes_all(&self, task: &TaskRow, exec: &str, files: &[(&str, &str)]) -> HostResult {
        let now = self.kit.ctx.store.task(&task.id).await.unwrap().unwrap();
        let (id, caller) = match now.owner {
            Some(agent) => (now.id.clone(), Caller { agent, session: 1, role: Role::Researcher, task: Some(now.id) }),
            None => self.give(task).await,
        };
        let main = self.git.rev("main").unwrap();
        *self.bench.head.lock().unwrap() = self.git.commit_all_on(&main, &format!("task/{id}"), files);
        self.finish(&caller, exec, json!({})).await
    }

    /// The same, and it is put on main.
    async fn lands(&self, task: &TaskRow, text: &str) {
        self.lands_all(task, &[(&task.data.files[0], text)]).await;
    }

    async fn lands_all(&self, task: &TaskRow, files: &[(&str, &str)]) {
        let r = self.writes_all(task, &format!("{}.done", task.id), files).await;
        assert!(r.end && !r.is_error && r.content.contains("go to main soon"), "{}", r.content);
        let store = &self.kit.ctx.store;
        assert_eq!(store.task(&task.id).await.unwrap().unwrap().state, TaskState::Gate);
        for (file, text) in files {
            self.git.land(file, text).await;
        }
        store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }

    async fn told(&self, task: &TaskRow) -> String {
        let before = Before {
            wave: tell(&self.kit.ctx, task).await.unwrap(),
            plan: pointer(&self.kit.ctx, task).await.unwrap(),
            ..Before::default()
        };
        packet((task, LeaseMode::Serial), ("task/T-001", &before), None, "x", None, &[], &[])
    }

    /// The open tasks that build the first slice.
    async fn slices(&self) -> Vec<TaskRow> {
        let mut open = self.kit.ctx.store.open_tasks(self.kit.ctx.run_id).await.unwrap();
        open.retain(TaskRow::builds_slice);
        open
    }

    /// The project has so many agents that build and so many that look things up.
    fn staff(&mut self, builders: u32, researchers: u32) {
        let mut settings = (*self.kit.ctx.settings).clone();
        for cluster in &mut settings.clusters {
            cluster.agents = if cluster.role == Role::Builder { builders } else { researchers };
        }
        self.kit.ctx.settings = Arc::new(settings);
        self.restart();
    }

    async fn line(&self) -> String {
        shown(&self.kit.ctx.store, "demo").await.unwrap().unwrap().line
    }

    /// The rest of the documents is there too: only the plan is missing.
    async fn all_there(&mut self) -> TaskRow {
        self.look().await;
        for task in self.papers().await {
            self.kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
        }
        assert!(self.look().await.is_empty() && self.writers().await.is_empty(), "nothing begins without the plan");
        let mut open = self.papers().await;
        assert_eq!(open.len(), 1, "{open:?}");
        open.remove(0)
    }
}

/// A task that somebody made by hand to write `file`.
async fn by_hand(l: &Loop, file: &str, deps: &[&str]) -> String {
    let task = NewTask {
        key: "hand".into(),
        cluster: "study".into(),
        title: format!("Write {file}"),
        kind: "research".into(),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData { files: vec![file.to_owned()], created_by: "owner".into(), ..TaskData::default() },
        ..NewTask::default()
    };
    l.kit.ctx.store.add_tasks(l.kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0)
}

#[tokio::test]
async fn twenty_begin_at_once_and_nothing_is_built_before_their_plan_is_there() {
    let mut l = Loop::waving(22).await;
    let store = l.kit.ctx.store.clone();
    assert!(l.look().await.is_empty());
    let open = store.open_tasks(l.kit.ctx.run_id).await.unwrap();
    assert_eq!(open.iter().filter(|t| t.writes_list()).count(), 1, "the list of goals is written beside it");
    let papers = l.papers().await;
    assert_eq!((papers.len(), open.len()), (20, 21));
    assert!(papers.iter().all(|t| t.cluster == "study" && t.priority == "path" && t.data.files[1].ends_with("/**")));
    assert_eq!(l.line().await, "planning: 0 of 20 documents");
    l.restart();
    l.look().await;
    assert_eq!(l.papers().await.len(), 20, "a restart begins nothing twice");

    // What each is told: its subject, the brief, and what the others write about.
    let people = papers.iter().find(|t| t.data.files[0] == "docs/research/people.md").unwrap();
    let told = l.told(people).await;
    for part in [
        "Who uses this, or reads its results",
        "You write one document and nothing else: `docs/research/people.md`. 20 agents",
        "> A tool that finds the same file twice.",
        "- The security design: `docs/plan/security.md`",
        "## Open questions",
    ] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    assert!(
        !told.contains("record what you find with `note`") && !told.contains("PLAN.md`; what it rests on"),
        "{told}"
    );

    // Code checks the form before anything goes to main.
    let r = l.writes(people, "c1", "Some words.\n").await;
    assert!(r.is_error && !r.end && r.content.contains("`## Decisions` is missing or empty"), "{}", r.content);

    // What is left open becomes documents of their own: none twice, and no more than there is room for.
    let ask = "- How many files does a large mail server hold?\n- Does the mail server hold many large files?\n- Which \
               file systems lie about sizes?";
    l.lands(people, &document(ask)).await;
    l.look().await;
    assert_eq!(l.line().await, "planning: 1 of 22 documents");
    let of = |file: &str| papers.iter().find(|t| t.data.files[0] == file).unwrap();
    l.lands(of("docs/plan/data.md"), &document("- Which checksum is the fastest here?")).await;
    l.look().await;
    let state = l.state().await;
    assert_eq!(
        (state.docs.len(), state.left.as_slice()),
        (22, &["Which checksum is the fastest here?".to_owned()][..])
    );
    let more: Vec<TaskRow> = l.papers().await.into_iter().filter(|t| t.data.files[0].contains("/q-")).collect();
    assert_eq!(more.len(), 2, "{more:?}");
    assert_eq!(more[0].data.files[0], "docs/research/q-files-large-mail-server-hold.md");
    let told = l.told(&more[0]).await;
    assert!(told.contains("a question that `docs/research/people.md` left open"), "{told}");

    // A goal list that is there meanwhile stays, and waits.
    let words = andaime_store::OutcomeData { says: "It finds".into(), kind: "journey".into(), ..Default::default() };
    store.put_outcome("demo", "FIND", 1, words).await.unwrap();
    let open = [l.all_there().await];
    assert_eq!(
        (open[0].title.as_str(), open[0].data.files.join(" ").as_str()),
        ("Make one plan of all documents", "docs/PLAN.md docs/parts/**")
    );
    assert_eq!(l.line().await, "planning: one agent makes one plan of 22 documents");
    let told = l.told(&open[0]).await;
    for part in [
        "- `docs/research/people.md`: Who it is for",
        "Open questions nobody looked into:\n\n- Which checksum is the fastest here?",
        "## For the owner",
    ] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }

    // The auditor sends it back once; what it asks the owner is on their desk when it is on main.
    l.auditor_says(json!({"decision": "send_back", "reasons": ["Parts: nobody writes the output"]}));
    let r = l.writes(&open[0], "p1", &plan(ASKS)).await;
    assert!(r.is_error && r.content.contains("- Parts: nobody writes the output"), "{}", r.content);
    // Seen live: it looked into main, found the old plan there, and sent the new one back for lacking what it had.
    let (seen, own) = (l.bench.checked_out.lock().unwrap().last().cloned(), l.bench.head.lock().unwrap().clone());
    assert_eq!(seen, Some(own), "it looks around in what it judges");
    let read = l.kit.script.next_request().await;
    assert!(read.contains("- `docs/plan/data.md`: The data") && read.contains("> ### core: `core/`"), "{read}");
    l.auditor_says(json!({"decision": "approve"}));
    l.lands(&open[0], &plan(ASKS)).await;
    assert!(l.kit.script.next_request().await.contains("It was sent back before for this:\n\n- Parts: nobody"));
    l.look().await;
    assert_eq!(l.writers().await.len(), 1, "now the work on the goals begins");
    assert_eq!(shown(&store, "demo").await.unwrap(), None);
    let writer = l.writers().await.remove(0).1;
    assert!(l.told(&writer).await.contains("The plan of the whole project is `docs/PLAN.md`"));

    // The owner decides otherwise: the plan is brought up to it, and nothing waits for that.
    let cards = store.open_cards(l.kit.ctx.run_id).await.unwrap();
    let card = cards.iter().find(|c| c.title == "Which name does it get?").unwrap();
    assert_eq!(card.line, "The plan leaves it to you. Until you answer: dupes");
    look::said(&l.kit.ctx, &Say::Plan { asks: card.title.clone(), option: 1 }).await.unwrap();
    l.look().await;
    let open = l.papers().await;
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].title, "Bring the plan up to what was said since");
    let told = l.told(&open[0]).await;
    assert!(told.contains("- The owner decided on \"Which name does it get?\": same (shorter, but taken"), "{told}");
    assert!(told.contains("Which name does it get? same (the owner decided)"), "{told}");
    l.auditor_says(json!({"decision": "approve"}));
    l.lands(&open[0], &plan("None.")).await;
    l.look().await;
    assert!(l.papers().await.is_empty());
    let whole = whole(&store, "demo").await.unwrap().unwrap();
    assert_eq!((whole.plan, whole.holds, whole.due.len(), whole.documents.len()), (Some("docs/PLAN.md"), false, 0, 22));
}

#[tokio::test]
async fn a_document_goes_to_the_next_agent_and_the_owner_can_take_one_out() {
    const LAW: &str = "docs/research/law.md";
    let mut l = Loop::waving(20).await;
    let (store, run) = (l.kit.ctx.store.clone(), l.kit.ctx.run_id);
    l.look().await;
    let papers = l.papers().await;

    // The controller stops before it wrote down which task has the document.
    let law = papers.iter().find(|t| t.data.files[0] == LAW).unwrap().clone();
    l.change(|w| w.docs.iter_mut().find(|d| d.file == LAW).unwrap().task = None).await;
    l.look().await;
    assert_eq!((l.doc(LAW).await.task, l.papers().await.len()), (Some(law.id.clone()), 20));

    // Its agent cannot do it, the next one is held, the third is held too: it goes on without.
    let (_, caller) = l.give(&law).await;
    let r = l.finish(&caller, "b1", json!({"outcome": "blocked", "reason": "every page wants an account"})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    for tries in 1..=2 {
        // One look takes it from the agent that had it, the next gives it to somebody else.
        l.look().await;
        l.look().await;
        let doc = l.doc(LAW).await;
        assert_eq!((doc.tries, doc.state), (tries, State::Open));
        let task = store.task(doc.task.as_deref().unwrap()).await.unwrap().unwrap();
        assert!(l.told(&task).await.contains("brought no document: "), "the next one reads why");
        store.set_task_state(&task.id, TaskState::Paused, None).await.unwrap();
    }
    l.look().await;
    assert_eq!((l.doc(LAW).await.state, l.papers().await.len()), (State::Without, 19));

    // The owner takes another one out.
    let feel = papers.iter().find(|t| t.data.files[0] == "docs/research/feel.md").unwrap();
    store.retire_task(run, &feel.id, "nobody looks at it").await.unwrap().unwrap();
    l.look().await;
    assert_eq!((l.doc("docs/research/feel.md").await.state, l.papers().await.len()), (State::Out, 18));
    assert_eq!(l.line().await, "planning: 0 of 18 documents");

    // In a new run the documents that are missing are asked for again.
    for task in l.papers().await {
        store.retire_task(run, &task.id, "x").await.unwrap().unwrap();
    }
    l.change(|w| w.docs.iter_mut().for_each(|d| d.task = Some("T-9999".into()))).await;
    l.look().await;
    assert_eq!(l.papers().await.len(), 18);
}

#[tokio::test]
async fn the_building_waits_an_hour_at_most_and_goes_on_without_a_plan_nobody_can_make() {
    let mut l = Loop::waving(20).await;
    let store = l.kit.ctx.store.clone();
    l.look().await;
    let first = l.papers().await.remove(0);
    l.lands(&first, &document("None.")).await;
    // Time in which nobody looked counts for a few minutes only.
    l.change(|w| w.seen -= 24 * HOLD_MS).await;
    l.look().await;
    let worked = l.state().await.worked;
    assert!((STEP_MS..STEP_MS + 60_000).contains(&worked), "{worked}");

    // After forty minutes the plan is made of what is there; what comes later is brought in later.
    l.change(|w| w.worked = GATHER_MS).await;
    l.look().await;
    let plan_task = l.papers().await.into_iter().find(|t| t.data.files[0] == PLAN).unwrap();
    assert!(l.told(&plan_task).await.contains("Not on main yet, and not waited for:"));
    let late = l.papers().await.remove(0);
    l.lands(&late, &document("- Is it too late for this?")).await;
    l.look().await;
    let state = l.state().await;
    assert_eq!((state.late.len(), state.left.len(), state.docs.len()), (1, 1, 20), "{state:?}");
    assert!(state.holds());

    l.change(|w| w.worked = HOLD_MS).await;
    l.look().await;
    assert!(!l.state().await.holds());
    let told = store.recent_events(5).await.unwrap();
    assert!(told.iter().any(|e| e.title.contains("the building begins beside it")), "{told:?}");
    assert!(!shown(&store, "demo").await.unwrap().unwrap().holds);

    // Nobody can make the plan.
    for _ in 0..TRIES {
        let task = l.papers().await.into_iter().find(|t| t.data.files[0] == PLAN).unwrap();
        store.set_task_state(&task.id, TaskState::Paused, None).await.unwrap();
        l.look().await;
        l.look().await;
    }
    assert!(l.state().await.lost);
    let told = store.recent_events(5).await.unwrap();
    assert!(told.iter().any(|e| e.title.contains("the building begins without")), "{told:?}");
    assert_eq!(l.papers().await.iter().filter(|t| t.data.files[0] == PLAN).count(), 0);
    assert_eq!(shown(&store, "demo").await.unwrap(), None);
}

#[tokio::test]
async fn a_new_brief_asks_again_only_what_it_touches() {
    let mut l = Loop::waving(20).await;
    let (store, repos) = (l.kit.ctx.store.clone(), l.kit.ctx.repos.clone());
    let put = async |text: &str| brief::replace((&store, &repos, None), "demo", text, None).await.unwrap();
    l.look().await;
    put(&BRIEF.replace("Linux.", "Linux and Windows.")).await;
    l.look().await;
    assert_eq!(l.papers().await.len(), 20, "each reads the brief as it is now");
    let plan_task = l.all_there().await;
    let told = l.told(&plan_task).await;
    assert!(told.contains("- The owner's brief says now: \"It runs on Linux and Windows.\""), "{told}");
    assert!(told.contains("- The owner's brief does not say any more: \"It runs on Linux.\""), "{told}");
    l.auditor_says(json!({"decision": "approve"}));
    l.lands(&plan_task, &plan("None.")).await;
    l.look().await;
    assert!(l.papers().await.is_empty());

    // With the plan there, one task follows a small change.
    put(&BRIEF.replace("Linux.", "Linux, Windows and macOS.")).await;
    l.look().await;
    let open = l.papers().await;
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].data.files, ["docs/PLAN.md", "docs/parts/**", "docs/plan/**", "docs/research/**"]);

    // Another project: all of it is asked anew, and what is built goes on beside it.
    l.git.land("docs/research/people.md", &document("None.")).await;
    put("# Chess\n\nA clock for chess.\nIt beeps.\n").await;
    l.look().await;
    let open = l.papers().await;
    assert_eq!((open.len(), l.state().await.holds()), (20, false));
    let told = l.told(&open[0]).await;
    assert!(told.contains("An earlier version of it is there") && told.contains("> It beeps."), "{told}");
}

#[tokio::test]
async fn the_owner_can_have_one_for_a_project_that_is_not_built_yet() {
    let mut l = Loop::new(&["A"]).await;
    let ctx = l.kit.ctx.clone();
    let why = async |anyway| start(&ctx, anyway).await.unwrap().unwrap_err();
    assert!(why(false).await.contains("has no brief"));
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    let asked = l.look().await;
    assert_eq!(asked.len(), 1, "none begins by itself for a project that was started without");

    let whole = start(&ctx, false).await.unwrap().unwrap();
    assert_eq!((whole.documents.len(), whole.most, whole.holds), (20, WAVE_TASKS, true));
    assert!(l.look().await.is_empty());
    assert_eq!(l.papers().await.len(), 20);
    assert!(why(true).await.contains("on already (planning: 0 of 20 documents)"));
    // What was begun is finished, and the next piece waits.
    l.merge(&asked[0].task.id).await;
    assert!(l.look().await.is_empty());

    let plan_task = l.all_there().await;
    l.lands(&plan_task, &plan("None.")).await;
    assert_eq!(l.look().await.len(), 1, "the building goes on");
    assert!(why(false).await.contains("has a plan already"));
    // Nor does it begin one by mistake where nobody remembers how the plan came to be.
    ctx.store.take_meta(&key("demo")).await.unwrap();
    assert!(why(false).await.contains("has a plan already"));
    assert!(start(&ctx, true).await.unwrap().is_ok());
}

#[tokio::test]
async fn a_project_that_is_being_built_has_one_only_when_the_owner_insists() {
    let mut l = Loop::new(&["A"]).await;
    let ctx = l.kit.ctx.clone();
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    let asked = l.look().await;
    l.merge(&asked[0].task.id).await;
    assert!(start(&ctx, false).await.unwrap().unwrap_err().contains("has landed already"));
    assert!(start(&ctx, true).await.unwrap().is_ok());
}
