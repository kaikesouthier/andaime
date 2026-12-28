//! The first wave on a pretend worker: twenty documents at once, their open questions, one plan of all of
//! it, and what follows when the owner says something.

use super::*;
use crate::run::prove::loop_tests::{Loop, Piece, asked_for};
use crate::run::supervisor::{Before, packet};
use andaime_agent::{HostResult, Role};
use andaime_store::{DispatchOutcome, FinishOutcome, LeaseMode};
use serde_json::json;
use std::collections::HashSet;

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

/// What a wave that was made by hand leaves: its plan has a form of its own.
const THEIRS: &str = "# fieldwork: the plan\n\n## 1. What it is\n\nA check.\n\n## 7. Open questions\n\n1. Which mirror has \
                      old images of the common routers?\n2. How long does one image take to unpack?\n3. What may it \
                      cost? Only the owner knows.\n";

#[tokio::test]
async fn a_wave_made_by_hand_gets_no_second_one_and_what_follows_a_plan_holds_for_it() {
    // It would begin one of its own: the settings allow it, and the project is new.
    let mut l = Loop::waving(60).await;
    let (store, repos) = (l.kit.ctx.store.clone(), l.kit.ctx.repos.clone());
    let found = by_hand(&l, "docs/research/vendors.md", &[]).await;
    let planned = by_hand(&l, "docs/plan/pipeline.md", &[]).await;
    let joins = by_hand(&l, "docs/PLAN.md", &[&found, &planned]).await;
    l.look().await;
    assert!(l.papers().await.is_empty(), "no second wave");
    let seen = shown(&store, "demo").await.unwrap().unwrap();
    assert_eq!((seen.line.as_str(), seen.holds, seen.by_hand), ("planning: 0 of 2 documents", false, true));
    assert!(start(&l.kit.ctx, true).await.unwrap().unwrap_err().contains("it is on already (planning: 0 of 2"));

    // Another brief: whoever made the tasks sees to them.
    let put = async |text: &str| brief::replace((&store, &repos, None), "demo", text, None).await.unwrap();
    put("# Chess\n\nA clock for chess.\nIt beeps.\n").await;
    l.look().await;
    l.restart();
    l.look().await;
    assert!(l.papers().await.is_empty(), "nor after the brief was replaced");

    // The others are told where all that is, but not those who write it.
    l.git.land("docs/research/vendors.md", "# Vendors\n").await;
    for id in [&found, &planned] {
        store.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    l.look().await;
    let seen = shown(&store, "demo").await.unwrap().unwrap();
    assert_eq!((seen.state, seen.done, seen.total), ("plan", 2, 2));
    let other = by_hand(&l, "src/main.rs", &[]).await;
    let ctx = l.kit.ctx.clone();
    let told = async |id: &str| pointer(&ctx, &store.task(id).await.unwrap().unwrap()).await.unwrap();
    assert!(told(&other).await.unwrap().contains("one plan is made of it: `docs/PLAN.md`, as soon as it is there"));
    assert_eq!(told(&joins).await, None);

    // Its plan is on main: what it leaves open becomes documents, but for what only the owner knows.
    l.git.land("docs/PLAN.md", THEIRS).await;
    store.set_task_state(&joins, TaskState::Merged, None).await.unwrap();
    l.look().await;
    assert!(told(&other).await.unwrap().contains("The plan of the whole project is `docs/PLAN.md`"));
    let mut papers = l.papers().await;
    papers.sort_by_key(|t| t.data.files[0] != "docs/PLAN.md");
    let files: Vec<&str> = papers.iter().map(|t| t.data.files[0].as_str()).collect();
    assert_eq!(
        files,
        [
            "docs/PLAN.md",
            "docs/research/q-mirror-old-images-common-routers.md",
            "docs/research/q-long-one-image-take-unpack.md"
        ],
        "the brief that was replaced meanwhile is brought into the plan"
    );
    let words = l.told(&papers[1]).await;
    for part in [
        "The project has a plan, `docs/PLAN.md`, and is built by it",
        "a question that `docs/PLAN.md` left open",
        "What the plan rests on is in `docs/research/` and `docs/plan/`",
    ] {
        assert!(words.contains(part), "{part}\n---\n{words}");
    }
    let words = l.told(&papers[0]).await;
    assert!(words.contains("\"A clock for chess.\"") && words.contains("Keep the form the plan has"), "{words}");
    assert!(!words.contains("`finish` checks it"), "{words}");
    // Nor does it say what code could read about how it starts and what can be built at once.
    assert!(words.contains("in a form that code can read") && words.contains("First slice:"), "{words}");
    let r = l.writes(&papers[0], "p1", &THEIRS.replace("A check.", "A clock.")).await;
    assert!(r.is_error && r.content.contains("no `## How it starts`"), "{}", r.content);
    assert!(l.slices().await.is_empty(), "nothing is built before it does");
    l.auditor_says(json!({"decision": "approve"}));
    l.lands(&papers[0], &format!("{}\n{FORM}", THEIRS.replace("A check.", "A clock."))).await;
    l.look().await;

    // One pass follows both answers, and the questions it still has are known.
    l.lands(&papers[1], &document("None.")).await;
    l.look().await;
    assert_eq!(l.papers().await.len(), 1, "it waits for the other one");
    l.lands(&papers[2], &document("- Does a large image need more memory?")).await;
    l.look().await;
    let open = l.papers().await;
    assert_eq!(open.len(), 1, "an answer may leave a question too: {open:?}");
    assert_eq!(open[0].data.files[0], "docs/research/q-large-image-need-more-memory.md");
    l.lands(&open[0], &document("None.")).await;
    l.look().await;
    let open = l.papers().await;
    assert_eq!((open.len(), open[0].title.as_str()), (1, "Bring the plan up to what was said since"));
    let words = l.told(&open[0]).await;
    assert_eq!(words.matches("was finished after the plan was begun").count(), 3, "{words}");
    l.auditor_says(json!({"decision": "approve"}));
    l.lands(&open[0], THEIRS).await;
    l.look().await;
    assert!(l.papers().await.is_empty() && l.state().await.left.is_empty());
    let whole = whole(&store, "demo").await.unwrap().unwrap();
    assert_eq!((whole.by_hand, whole.plan, whole.documents.len()), (true, Some("docs/PLAN.md"), 3));
}

#[tokio::test]
async fn a_plan_that_is_there_when_the_controller_comes_up_is_followed_too() {
    // As a project that runs when this version begins: no wave in its settings, its plan on main.
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    brief::keep(&store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    l.git.land("docs/PLAN.md", THEIRS).await;
    l.look().await;
    assert!(load(&store, "demo").await.unwrap().is_none(), "a plan alone may be about anything");
    assert!(start(&l.kit.ctx, false).await.unwrap().unwrap_err().contains("has a plan already"));

    l.git.land("docs/research/vendors.md", "# Vendors\n").await;
    l.look().await;
    assert_eq!(l.papers().await.len(), 2);
    assert_eq!(shown(&store, "demo").await.unwrap(), None);
    assert!(l.state().await.line().ends_with("its open questions are looked into: 2"));
    assert!(start(&l.kit.ctx, false).await.unwrap().unwrap_err().contains("has a plan already"));

    // Later it is made anew as a map of parts: a task is told the one its files belong to.
    let map = THEIRS
        .replace("A check.", "| part | folder | file |\n|---|---|---|\n| scan | `scan/` | `docs/parts/scan.md` |");
    l.git.land("docs/PLAN.md", &map).await;
    let scans = by_hand(&l, "scan/main.rs", &[]).await;
    let told = async || pointer(&l.kit.ctx, &store.task(&scans).await.unwrap().unwrap()).await.unwrap().unwrap();
    assert!(told().await.starts_with("The map of the whole project is `docs/PLAN.md`: read it"), "no such part yet");
    l.git.land("docs/parts/scan.md", "# Scan\n").await;
    let told = told().await;
    assert!(
        told.contains("the part in `docs/parts/scan.md`. Read these two") && told.contains("they are enough"),
        "{told}"
    );
}

/// A part of the plan that leaves `asks` open.
fn part(about: &str, asks: &str) -> String {
    format!(
        "# {about}\n\nShort.\n\n## Decided\n\n- One thread for each disk. (docs/plan/data.md)\n\n## Settled\n\nNone.\n\n\
         ## Needs from others\n\nNone.\n\n## First piece\n\nIt lists files.\n\n## Open questions\n\n- Owner: its name?\n\
         - {asks}\n"
    )
}

#[tokio::test]
async fn what_is_too_much_for_one_agent_is_joined_in_parts_and_the_plan_is_a_map_of_them() {
    const LAW: &str = "docs/research/law.md";
    let mut l = Loop::waving(60).await;
    let store = l.kit.ctx.store.clone();
    l.look().await;
    let papers = l.papers().await;
    let of = |file: &str| papers.iter().find(|t| t.data.files[0] == file).unwrap().clone();

    // A long document is taken. Its writer only hears once that it could be parted.
    let data = of("docs/plan/data.md");
    let long = document("None.").replace("Short.", &"Every field has a reason. ".repeat(600));
    let r = l.writes(&data, "c1", &long).await;
    assert!(
        r.is_error && r.content.contains("one remark before it is taken: `docs/plan/data.md` has 15"),
        "{}",
        r.content
    );
    assert!(r.content.contains("Leave nothing out for it") && r.content.contains("`docs/plan/data/`"), "{}", r.content);
    l.lands(&data, &long).await;

    // All but one are there, and long: the areas that wait for nothing begin at once.
    for task in papers.iter().filter(|t| ![LAW, "docs/plan/data.md"].contains(&t.data.files[0].as_str())) {
        store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }
    l.change(|w| w.docs.iter_mut().filter(|d| d.chars == 0).for_each(|d| d.chars = 6_000)).await;
    l.look().await;
    let parts = |open: Vec<TaskRow>| -> Vec<TaskRow> {
        open.into_iter().filter(|t| t.data.files[0].starts_with("docs/parts/")).collect()
    };
    let begun = parts(l.papers().await);
    let files: Vec<&str> = begun.iter().map(|t| t.data.files[0].as_str()).collect();
    assert_eq!(files, ["docs/parts/product.md", "docs/parts/building.md", "docs/parts/proof.md"]);
    assert_eq!(l.line().await, "planning: 19 of 20 documents");
    let building = &begun[1];
    assert!(building.data.files.contains(&"docs/plan/data.md".to_owned()), "it may correct what is wrong");
    let told = l.told(building).await;
    for part in [
        "Yours is: How it is built: its parts, their borders, data and interfaces. You write `docs/parts/building.md`",
        "- `docs/plan/data.md`: The data",
        "`docs/parts/building/<what>.md`",
        "- Security, law, faults and known traps",
        "> A tool that finds the same file twice.",
    ] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }

    // The last area waits for the answer to what its document left open.
    l.lands(&of(LAW), &document("- Who may read a mail server?")).await;
    l.look().await;
    assert_eq!(parts(l.papers().await).len(), 3);
    let asked = l.papers().await.into_iter().find(|t| t.data.files[0].contains("/q-")).unwrap();
    l.lands(&asked, &document("None.")).await;
    l.look().await;
    let safety = parts(l.papers().await).into_iter().find(|t| t.data.files[0] == "docs/parts/safety.md").unwrap();
    assert!(safety.data.files.contains(&asked.data.files[0]));
    assert_eq!(l.line().await, "planning: 21 documents are joined in 4 parts, 0 of them there");

    // A part has its form, and names every file beside it. One that nobody brings holds up nothing.
    let r = l.writes(building, "p1", "# Building\n").await;
    assert!(r.is_error && r.content.contains("`## Decided` is missing"), "{}", r.content);
    let (text, scan) = (part("building", "How fast is one disk?"), ("docs/parts/building/scan.md", "# Scan\n"));
    let r = l.writes_all(building, "p2", &[("docs/parts/building.md", &text), scan]).await;
    assert!(r.is_error && r.content.contains("does not name `docs/parts/building/scan.md`"), "{}", r.content);
    let text = text.replace("Short.", "The scan: `docs/parts/building/scan.md`.");
    l.lands_all(building, &[("docs/parts/building.md", &text), scan]).await;
    l.lands(&safety, &part("safety", "Which checksum breaks least often?")).await;
    l.lands(&begun[2], &part("proof", "Where do we get old images?")).await;
    for _ in 0..TRIES {
        let product = parts(l.papers().await).into_iter().find(|t| t.data.files[0] == files[0]).unwrap();
        store.set_task_state(&product.id, TaskState::Paused, None).await.unwrap();
        l.look().await;
        l.look().await;
    }

    // One agent makes the map. It leads whoever builds to one part, and what is open is looked into.
    let open = l.papers().await;
    assert_eq!((open.len(), open[0].title.as_str()), (1, "Make one map of all parts of the plan"));
    let told = l.told(&open[0]).await;
    for part in [
        "- `docs/parts/safety.md`: Security, law, faults and known traps, of 6 documents",
        "Nobody joined these, so read them yourself:\n\n- `docs/research/people.md`",
        "| Part | Folder | Its file |",
        "Leave nothing out to save room",
    ] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    let map = |table: &str| {
        format!(
            "# The map: dupes\n\nA tool.\n\n{}\n\n## Parts\n\n{table}\n\n## Between the parts\n\nNone.\n\n## Rules for all\n\n\
             None.\n\n## Order\n\n1. Scan.\n\n## Not covered\n\nNone.\n\n## Risks\n\nNone.\n\n## For the owner\n\nNone.\n",
            FORM.split("\n\n## Parts").next().unwrap()
        )
    };
    let r = l.writes(&open[0], "m1", &map("| scan | `src/scan/` |\n|---|---|")).await;
    assert!(r.is_error && r.content.contains("its folder and its file in `docs/parts/`"), "{}", r.content);
    assert!(r.content.contains("does not name `docs/parts/safety.md`"), "{}", r.content);
    assert!(r.content.contains("a column `First slice`"), "{}", r.content);
    let table = "| Part | Folder | Its file | First slice |\n|---|---|---|---|\n| scan | `src/scan/` | \
                 `docs/parts/building/scan.md` | it lists files |\n| all else | `src/` | `docs/parts/building.md` | none \
                 |\n\nFor all: `docs/parts/safety.md`, `docs/parts/proof.md`.";
    l.auditor_says(json!({"decision": "approve"}));
    l.lands(&open[0], &map(table)).await;
    let read = l.kit.script.next_request().await;
    assert!(read.contains("the plan is a map of these") && read.contains("- `docs/parts/proof.md`"), "{read}");
    l.look().await;
    let builds = by_hand(&l, "src/scan/walk.rs", &[]).await;
    let told = pointer(&l.kit.ctx, &store.task(&builds).await.unwrap().unwrap()).await.unwrap().unwrap();
    assert!(told.contains("the part in `docs/parts/building/scan.md`. Read these two"), "{told}");
    let asks: Vec<String> = l.papers().await.into_iter().map(|t| t.title).collect();
    assert_eq!(asks, ["How fast is one disk?", "Where do we get old images?", "Which checksum breaks least often?"]);
    let whole = whole(&store, "demo").await.unwrap().unwrap();
    assert_eq!((whole.parts.len(), whole.parts[0].state, whole.documents.len()), (4, State::Without, 24));

    // Its first slice is built by the rows of the map, and who builds one is told the part it belongs to.
    let slices = l.slices().await;
    assert_eq!((slices.len(), slices[0].data.files.as_slice()), (1, &["src/scan/**".to_owned()][..]));
    let told = pointer(&l.kit.ctx, &slices[0]).await.unwrap().unwrap();
    assert!(told.contains("the part in `docs/parts/building/scan.md`"), "{told}");
}

#[tokio::test]
async fn with_the_plan_there_all_tests_and_the_whole_first_slice_begin_at_once() {
    let mut l = Loop::waving(20).await;
    l.kit.script.otherwise(|| crate::run::testkit::call_answer(&[("v", "verdict", json!({"decision": "approve"}))]));
    let store = l.kit.ctx.store.clone();
    l.look().await;
    for (rank, id, needs) in [(1, "A", &[][..]), (2, "B", &["A"]), (3, "C", &["B"])] {
        l.untested(id, rank, needs).await;
    }
    let plan_task = l.all_there().await;
    l.staff(4, 4);
    l.lands(&plan_task, &plan("None.")).await;
    l.look().await;

    // Nobody waits for a first test: the plan says how the product starts.
    let (version, recipe) = crate::run::prove::recipe(&l.kit.ctx).await.unwrap().unwrap();
    assert_eq!((version, recipe.build.as_str(), recipe.start.len()), (1, "sh ./build.sh", 1));
    let writers = l.writers().await;
    assert_eq!(writers.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["A", "B", "C"], "C needs B, B needs A");
    let told = crate::run::prove::write::tell_writer(&l.kit.ctx, &writers[1].1).await.unwrap().unwrap();
    for part in ["How the product starts is decided", "What it needs has no test yet", "**A: A works**"] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }

    let slices = l.slices().await;
    assert_eq!(slices.len(), 2, "the third part gives the first slice nothing: {slices:?}");
    assert_eq!(
        (
            slices[0].title.as_str(),
            slices[0].data.files.as_slice(),
            slices[0].cluster.as_str(),
            slices[0].kind.as_str()
        ),
        ("First slice 1: it finds two files.", &["core/**".to_owned()][..], "core", "build")
    );
    let (frame, other) = (l.told(&slices[0]).await, l.told(&slices[1]).await);
    for part in ["You make the frame too", "- output (out/): it prints them.", "build: \"sh ./build.sh\""] {
        assert!(frame.contains(part), "{part}\n---\n{frame}");
    }
    assert!(other.contains("Somebody else makes the frame") && other.contains("> it prints them."), "{other}");
    assert_eq!(l.state().await.line(), "the plan is there: docs/PLAN.md; 0 of 2 pieces of the first slice are built");
    l.restart();
    l.look().await;
    assert_eq!((l.slices().await.len(), l.writers().await.len()), (2, 3), "a restart begins nothing twice");

    // The tests are there first: the goals wait for the first slice, and that is no rest.
    for (id, task) in l.writers().await {
        l.new_test(&id, 30).await;
        store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }
    assert!(l.look().await.is_empty());
    let told = store.recent_events(20).await.unwrap();
    assert!(!told.iter().any(|e| e.title.starts_with("Nothing is worked on")), "{told:?}");

    // The frame goes to the next builder when the first got nowhere.
    let caller = l.build(&slices[0].id, &[("core/half.rs", "x = 1\n")]).await;
    let r = l.finish(&caller, "h1", json!({"outcome": "blocked", "reason": "there is no compiler"})).await;
    assert!(r.end && !r.is_error && !r.content.contains("overseer"), "{}", r.content);
    l.look().await;
    l.look().await;
    let again = l.slices().await.into_iter().find(|t| t.title == slices[0].title).unwrap();
    assert_ne!(again.id, slices[0].id);
    let told = l.told(&again).await;
    assert!(told.contains("before you did not get it to main: there is no compiler"), "{told}");
    assert!(told.contains(&format!("What {} wrote is pushed", slices[0].id)), "{told}");

    // It is on main: A is worked on, and what needs A is begun beside it.
    l.git.land("core/a.rs", "x = 1\n").await;
    store.set_task_state(&again.id, TaskState::Merged, None).await.unwrap();
    let mut pieces = l.look().await;
    let of = |p: &Piece| (p.task.data.outcome.clone().unwrap(), p.task.data.in_advance);
    let on: Vec<(String, bool)> = pieces.iter().map(of).collect();
    assert_eq!(on, [("A".to_owned(), false), ("B".to_owned(), true), ("C".to_owned(), true)]);
    assert_eq!((pieces[0].task.priority.as_str(), pieces[1].task.priority.as_str()), ("path", "normal"));
    let text = &pieces[1].text;
    assert!(text.contains("### Built in advance") && text.contains("stands on A (\"A works\")"), "{text}");
    // Its steps are built one after the other, and none of it is a try.
    let mut pieces = pieces.split_off(1);
    for step in ["step 1: the page opens", "step 2: the account is made", "step 3: they are signed in"] {
        let titles: Vec<&str> = pieces.iter().map(|p| p.task.title.as_str()).collect();
        assert_eq!(titles, [format!("B {step}"), format!("C {step}")]);
        for piece in &pieces {
            l.merge(&piece.task.id).await;
        }
        pieces = l.look().await;
    }
    let run = l.kit.ctx.run_id;
    let of_b = crate::run::prove::write::pieces(store.outcome_tasks(run, "B").await.unwrap());
    let ended = of_b.iter().filter(|t| !t.state.is_open()).count();
    assert_eq!((ended, crate::run::prove::next::tries(&l.row("B").await, &of_b)), (3, 0));
    assert!(pieces.is_empty(), "nobody tried them yet: {pieces:?}");

    // Seen live: twenty goals waited so for others while their tests named a fault for hours. Each is mended,
    // but not for ever: the cause may be what it waits for.
    l.land("A").await;
    pieces = l.look().await;
    for _ in 0..2 {
        assert_eq!(asked_for(&pieces).into_iter().collect::<HashSet<_>>(), HashSet::from(["A", "B", "C"]));
        l.land("A").await;
        for piece in pieces.iter().filter(|p| p.outcome() != "A") {
            assert!(!piece.task.data.in_advance);
            assert_eq!(piece.task.priority, "normal", "what waits for nobody goes first");
            for part in ["### What it stands on is not finished", "which others build at the same time"] {
                assert!(piece.text.contains(part), "{part}\n---\n{}", piece.text);
            }
            l.merge(&piece.task.id).await;
        }
        pieces = l.look().await;
    }
    assert!(!asked_for(&pieces).contains(&"B"), "{pieces:?}");

    // A works: B goes on like any other.
    l.bench.of.lock().unwrap().push(("A", 3));
    l.land("A").await;
    let pieces = l.look().await;
    assert_eq!(pieces.iter().map(of).collect::<Vec<_>>(), [("B".to_owned(), false)]);
    assert!(!pieces[0].text.contains("### Built in advance"));
}

#[tokio::test]
async fn a_project_that_began_with_work_builds_its_outcomes_side_by_side() {
    for (stands, first) in [(false, vec!["A"]), (true, vec!["A", "B"])] {
        let mut l = Loop::new(&["A", "B"]).await;
        let ctx = l.kit.ctx.clone();
        let policy = andaime_store::LeasePolicy::Optimistic;
        brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), stands, ..Brief::default() }).await.unwrap();
        assert_eq!(asked_for(&l.look().await), first, "it stands: {stands}");
        assert_eq!(ground(&ctx).await.unwrap().ground, if stands { Ground::There } else { Ground::Unplanned });

        // What has no test yet is begun too, and nobody is sent to a plan that is not there.
        l.untested("D", 3, &[]).await;
        assert!(l.look().await.is_empty(), "who writes its test is not known yet");
        for (_, task) in l.writers().await {
            l.kit.add_agent("research-01").await;
            let given = ctx.store.dispatch_task_leased(&task.id, "research-01", "w-1", task.data, policy).await;
            assert!(matches!(given.unwrap(), DispatchOutcome::Claimed));
        }
        l.pool(20);
        let pieces = l.look().await;
        assert_eq!(asked_for(&pieces), if stands { vec!["D"] } else { vec![] });
        for Piece { text, .. } in &pieces {
            assert!(text.contains("Build on what the repository has") && !text.contains(PLAN), "{text}");
        }

        // Seen live: its builder found the step done, and one more was sent to find the same, until there was
        // a test. The next step is begun, and the test has the last word.
        for piece in pieces {
            let id = piece.task.id.clone();
            l.kit.add_agent("builder-01").await;
            let given = ctx.store.dispatch_task_leased(&id, "builder-01", "w-1", piece.task.data, policy).await;
            assert!(matches!(given.unwrap(), DispatchOutcome::Claimed));
            let cause = crate::run::prove::ahead::FOUND_DONE;
            let result = json!({"summary": "nothing to do"});
            let back = ctx.store.hand_back_task(ctx.run_id, &id, "builder-01", &result, cause, "/api answers so").await;
            assert!(matches!(back.unwrap(), FinishOutcome::Done(_)));
            assert!(l.look().await.is_empty(), "that one is ended first");
            assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Replaced);
            let next = l.look().await.remove(0).task;
            assert_eq!((next.data.outcome.as_deref(), next.data.step), (Some("D"), Some(2)), "{next:?}");
            // It works meanwhile: what was handed back is not left over.
            l.kit.add_agent("builder-02").await;
            let given = ctx.store.dispatch_task_leased(&next.id, "builder-02", "w-1", next.data, policy).await;
            assert!(matches!(given.unwrap(), DispatchOutcome::Claimed));
            let back = ctx.store.hand_back_task(ctx.run_id, &next.id, "builder-02", &result, "blocked", "no").await;
            assert!(matches!(back.unwrap(), FinishOutcome::Done(_)));
            l.new_test("D", 30).await;
            l.bench.of.lock().unwrap().push(("D", 3));
            for _ in 0..3 {
                l.look().await;
            }
            assert_eq!(ctx.store.task(&next.id).await.unwrap().unwrap().state, TaskState::Replaced);
        }
    }
}

#[tokio::test]
async fn a_project_that_is_being_built_is_not_cut_into_pieces_any_more() {
    let mut l = Loop::new(&["A"]).await;
    let ctx = l.kit.ctx.clone();
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    assert_eq!(l.look().await.len(), 1);
    l.land("A").await;
    save(&ctx.store, "demo", &Wave { there: true, version: 1, ..Wave::default() }).await.unwrap();
    l.git.land(PLAN, &plan("None.")).await;
    l.look().await;
    assert!(l.slices().await.is_empty() && l.papers().await.is_empty());
    assert_eq!(ground(&ctx).await.unwrap().ground, Ground::There);
    let (version, recipe) = crate::run::prove::recipe(&ctx).await.unwrap().unwrap();
    assert_eq!((version, recipe.build.as_str()), (1, "make"), "what is so today stays so");
}

/// Seen live: a first goal was begun before the plan was there. So nothing was cut, and one agent after the
/// other, seven in all, tried to make alone what the whole project stands on, while a hundred waited.
#[tokio::test]
async fn goals_that_brought_nothing_yet_make_way_for_the_first_slice() {
    let mut l = Loop::new(&["A", "B"]).await;
    let ctx = l.kit.ctx.clone();
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    let begun = l.look().await.remove(0).task;
    // As the version before this one left it.
    save(&ctx.store, "demo", &Wave { there: true, cut: true, version: 1, ..Wave::default() }).await.unwrap();
    l.git.land(PLAN, &plan("None.")).await;
    let caller = l.build(&begun.id, &[("core/half.rs", "x = 1\n")]).await;
    assert!(l.look().await.is_empty());
    let titles: Vec<String> = l.slices().await.into_iter().map(|t| t.title).collect();
    assert_eq!(titles, ["First slice 2: it prints them."], "its builder makes the frame, and nobody waits for them");
    assert_eq!(ground(&ctx).await.unwrap().ground, Ground::Slice);

    let r = l.finish(&caller, "h1", json!({"outcome": "blocked", "reason": "all of it is missing"})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert!(l.look().await.is_empty(), "no goal is begun beside the first slice");
    l.look().await;
    assert_eq!(ctx.store.task(&begun.id).await.unwrap().unwrap().state, TaskState::Replaced);
    let mut slices = l.slices().await;
    slices.sort_by(|a, b| a.title.cmp(&b.title));
    assert_eq!(slices.len(), 2, "{slices:?}");
    let (frame, other) = (l.told(&slices[0]).await, l.told(&slices[1]).await);
    for part in ["did not get it to main: all of it is missing", &format!("What {} wrote is pushed", begun.id)] {
        assert!(frame.contains(part) && !other.contains(part), "{part}\n---\n{frame}");
    }
    l.look().await;
    assert_eq!(l.slices().await.len(), 2, "it is cut once");
}

/// Seen live: a goal passed its test on an empty main, for the recipe started what the test had brought, and
/// somebody who was to mend it ended with "there is nothing here". So the project was taken for one that is
/// being built. For five hours one agent after the other went at its first goal, and the rest waited.
#[tokio::test]
async fn a_project_with_nothing_on_main_is_never_taken_for_one_that_is_being_built() {
    let mut l = Loop::of_brief(Brief { text: BRIEF.into(), ..Brief::default() }).await;
    let ctx = l.kit.ctx.clone();
    let recipe = Recipe { build: "make".into(), build_secs: 60, ..Recipe::default() };
    ctx.store.put_proof("demo", None, serde_json::to_value(recipe).unwrap(), "owner").await.unwrap();
    l.tested("A", 0, &[]).await;
    l.tested("B", 1, &["A"]).await;
    let first = l.look().await.remove(0).task;
    l.ends(&first, TaskState::Merged).await;
    ctx.store.outcome_reached("demo", "B", 1).await.unwrap();
    let passed_over = Wave { there: true, cut: true, looked_back: true, version: 1, ..Wave::default() };
    save(&ctx.store, "demo", &passed_over).await.unwrap();
    // Its plan does not say what its parts give the first slice: that is asked for once.
    l.git.land(PLAN, "# Plan\n\n## Parts\n\nOne does the work, one prints it.\n").await;
    l.look().await;
    assert_eq!(l.papers().await.len(), 1);
    assert_eq!(l.row("B").await.best, 0, "nothing worked");
    l.look().await;
    assert_eq!((l.papers().await.len(), l.slices().await.len()), (1, 0));
    assert_eq!(ground(&ctx).await.unwrap().ground, Ground::Slice);
}

/// Seen live: ninety agents of four projects wrote tests at once, builders among them. Each turn at a model
/// took three times as long for everybody, and nobody was left to begin on a goal.
#[tokio::test]
async fn a_few_tests_are_written_at_once_and_builders_are_kept_for_what_can_begin() {
    let mut l = Loop::new(&["A", "B"]).await;
    let ctx = l.kit.ctx.clone();
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    let wave = Wave { there: true, cut: true, looked_back: true, version: 1, ..Wave::default() };
    save(&ctx.store, "demo", &wave).await.unwrap();
    for (rank, id) in (3..).zip(["C", "D", "E", "F", "G", "H"]) {
        l.untested(id, rank, &["A"]).await;
    }
    let pieces = l.look().await;
    let on: Vec<bool> = pieces.iter().map(|p| p.task.data.in_advance).collect();
    assert_eq!(on, [false, true], "A is worked on, and B is begun beside it");
    let writers = l.writers().await;
    let on: Vec<(&str, &str)> = writers.iter().map(|(id, t)| (id.as_str(), t.cluster.as_str())).collect();
    assert_eq!(on, [("C", "study"), ("D", "study"), ("E", "study"), ("F", "study")], "both builders are taken");

    // Many more agents have nothing to do, and one more test is begun: a quarter of the team is at them.
    l.staff(2, 20);
    l.look().await;
    assert_eq!(l.writers().await.len(), 5);
    l.new_test("C", 30).await;
    ctx.store.set_task_state(&writers[0].1.id, TaskState::Merged, None).await.unwrap();
    l.look().await;
    let ids: Vec<String> = l.writers().await.into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, ["D", "E", "F", "G", "H"], "the next takes its place");
}

/// Seen live: a plan left forty questions open. As many agents looked into them, and the builders waited for
/// their turn at the models.
#[tokio::test]
async fn what_a_plan_leaves_open_is_looked_into_a_few_at_a_time() {
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    brief::keep(&store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    l.git.land("docs/research/vendors.md", "# Vendors\n").await;
    let open = "- Which mirror has old images of the common routers?\n- How long does one image take to unpack?\n\
                - Under which licence are the names of vendors?\n- Do two checksums ever collide in practice?\n\
                - What does a phone show of a wide table?\n- Where do error reports of customers go?\n";
    l.git.land(PLAN, &format!("{}\n## Open questions\n\n{open}", plan("None."))).await;
    l.look().await;
    let first = l.papers().await;
    assert_eq!(first.len(), BESIDE_BUILDING, "{first:?}");
    assert!(first.iter().all(|t| t.priority == "normal"), "whoever builds goes first");
    store.set_task_state(&first[0].id, TaskState::Merged, None).await.unwrap();
    l.look().await;
    assert_eq!(l.papers().await.len(), BESIDE_BUILDING, "the next takes its place");
}

/// A project that was done and is started again has a new run, and none of the tasks that built it.
#[tokio::test]
async fn what_an_earlier_run_built_is_not_begun_anew() {
    let mut l = Loop::new(&["A", "B"]).await;
    let ctx = l.kit.ctx.clone();
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    ctx.store.outcome_reached("demo", "A", 1).await.unwrap();
    save(&ctx.store, "demo", &Wave { there: true, version: 1, ..Wave::default() }).await.unwrap();
    l.git.land("src/a.rs", "x = 2\n").await;
    l.git.land(PLAN, &plan("None.")).await;
    assert!(!l.look().await.is_empty(), "the goals go on at once");
    assert!(l.slices().await.is_empty() && l.papers().await.is_empty());
}

impl Loop {
    /// A project in which A worked once, with a plan on main, and `builders` agents that build beside one
    /// that looks things up. The pool may add `more`.
    async fn planned(builders: u32, more: u32) -> Self {
        let mut l = Self::new(&["A"]).await;
        let store = l.kit.ctx.store.clone();
        brief::keep(&store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
        store.outcome_reached("demo", "A", 1).await.unwrap();
        save(&store, "demo", &Wave { there: true, version: 1, ..Wave::default() }).await.unwrap();
        l.git.land(PLAN, &plan("None.")).await;
        l.staff(builders, 1);
        l.pool(more);
        l
    }

    fn pool(&mut self, more: u32) {
        let mut settings = (*self.kit.ctx.settings).clone();
        (settings.pool.autoscale, settings.pool.max_extra) = (more > 0, more);
        self.kit.ctx.settings = Arc::new(settings);
        self.restart();
    }

    async fn ends(&self, task: &TaskRow, state: TaskState) {
        self.kit.ctx.store.set_task_state(&task.id, state, None).await.unwrap();
    }
}

/// Seen live: of 35 outcomes 9 had a task, for the pool adds no builder before work waits for one, and no
/// work was handed out before a builder was free.
#[tokio::test]
async fn what_has_no_test_yet_is_built_while_it_is_written_by_as_many_as_the_team_may_have() {
    let mut l = Loop::planned(2, 0).await;
    for (rank, id) in [(1, "B"), (2, "C"), (3, "D"), (4, "E")] {
        l.untested(id, rank, &[]).await;
    }
    assert_eq!(asked_for(&l.look().await), ["A"], "who writes the tests is not known yet");
    assert_eq!(l.writers().await.len(), 4);
    for (_, task) in l.writers().await {
        l.give(&task).await;
    }
    l.kit.add_agent("builder-01").await;
    assert!(l.look().await.is_empty(), "both builders have work, and nobody comes to help them");

    l.pool(20);
    let pieces = l.look().await;
    assert_eq!(asked_for(&pieces), ["B", "C", "D", "E"]);
    let Piece { task, text } = &pieces[0];
    assert_eq!((task.title.as_str(), task.priority.as_str()), ("B step 1: the page opens", "normal"));
    assert_eq!(task.data.not_by, ["research-01"], "whoever knows the test builds nothing for it");
    assert!(text.contains("### Built in advance") && text.contains("Its test is written at the same time"), "{text}");
    assert!(!text.contains("stands on"), "{text}");

    // A step that two builders gave up waits until the machine can try it.
    l.ends(task, TaskState::Replaced).await;
    let again = l.look().await;
    assert_eq!(asked_for(&again), ["B"]);
    l.ends(&again[0].task, TaskState::Replaced).await;
    assert!(l.look().await.is_empty());

    // The test is there: from now on it says what is next, and what was built in advance is no try.
    let writer = l.writers().await.remove(0).1;
    l.new_test("B", 30).await;
    l.ends(&writer, TaskState::Merged).await;
    l.bench.of.lock().unwrap().push(("B", 1));
    let pieces = l.look().await;
    assert_eq!(pieces.iter().map(|p| p.task.title.as_str()).collect::<Vec<_>>(), ["B step 2: the account is made"]);
    assert!(!pieces[0].task.data.in_advance && !pieces[0].text.contains("### Built in advance"));
}

/// A builder who waited for a test that is mended would wait for hours.
#[tokio::test]
async fn what_has_a_wrong_test_is_built_while_it_is_mended() {
    let mut l = Loop::planned(4, 0).await;
    l.tested("B", 1, &[]).await;
    l.bench.of.lock().unwrap().push(("B", 0));
    l.bench.says_of.lock().unwrap().push(("B", "broken the test has no address"));
    let pieces = l.look().await;
    let of: Vec<(&str, bool)> = pieces.iter().map(|p| (p.task.title.as_str(), p.task.data.in_advance)).collect();
    assert_eq!(of, [("A step 1: the page opens", false), ("B step 1: the page opens", true)]);
    assert!(!pieces[1].text.contains("the test has no address"), "{}", pieces[1].text);
}
