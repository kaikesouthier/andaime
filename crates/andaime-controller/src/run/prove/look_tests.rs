//! The first look on a pretend worker: from a brief to the list, its first test and its first piece
//! of work, and what follows when the owner says something new.

use super::desk::Desk;
use super::list::tests::{brief_of, files_of};
use super::*;
use crate::brief::Brief;
use crate::run::Caller;
use crate::run::desk::{Action, CardOption};
use crate::run::prove::apart::tests::with_boxes;
use crate::run::prove::loop_tests::{Loop, asked_for};
use crate::run::prove::words::Place;
use crate::run::prove::{all_work, write};
use andaime_agent::{HostResult, Role};
use andaime_store::{CardRow, OutcomeState};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn brief(name: &str) -> Brief {
    Brief { text: brief::check(brief_of(name)).unwrap(), ..Brief::default() }
}

/// The files of a list, by their name in its folder.
type Files = BTreeMap<String, String>;

/// `files` with what `change` makes of the one called `name`.
fn with(mut files: Files, name: &str, change: impl FnOnce(&mut Value)) -> Files {
    let mut body: Value = serde_json::from_str(&files[name]).unwrap();
    change(&mut body);
    files.insert(name.to_owned(), body.to_string());
    files
}

impl Loop {
    /// The open task that makes the list.
    async fn reader(&self) -> Option<TaskRow> {
        let open = self.kit.ctx.store.open_tasks(self.kit.ctx.run_id).await.unwrap();
        let mut readers = open.into_iter().filter(TaskRow::writes_list);
        let reader = readers.next();
        assert!(readers.next().is_none(), "one reads it at a time");
        reader
    }

    /// Has the agent of `task` write `files` and finish.
    async fn hand_in(&self, task: &TaskRow, exec: &str, files: &Files) -> HostResult {
        let now = self.kit.ctx.store.task(&task.id).await.unwrap().unwrap();
        let (id, caller) = match now.owner {
            Some(agent) => (now.id.clone(), Caller { agent, session: 1, role: Role::Researcher, task: Some(now.id) }),
            None => self.give(task).await,
        };
        let named: Vec<(String, &str)> =
            files.iter().map(|(name, text)| (format!("{}/{name}", list::FOLDER), text.as_str())).collect();
        let named: Vec<(&str, &str)> = named.iter().map(|(name, text)| (name.as_str(), *text)).collect();
        let main = self.git.rev("main").unwrap();
        *self.bench.head.lock().unwrap() = self.git.commit_all_on(&main, &format!("task/{id}"), &named);
        self.finish(&caller, exec, json!({})).await
    }

    async fn look_state(&self) -> Look {
        load(&self.kit.ctx.store, "demo").await.unwrap()
    }

    /// Reads the brief to its end with `files`, which the auditor takes.
    async fn list_made(&mut self, files: &Files) {
        self.look().await;
        let task = self.reader().await.unwrap();
        self.auditor_says(json!({"decision": "approve"}));
        let r = self.hand_in(&task, "c-made", files).await;
        assert!(r.end && !r.is_error, "{}", r.content);
        self.kit.script.next_request().await;
    }

    async fn states(&self) -> Vec<(String, OutcomeState, String)> {
        let rows = rows(&self.kit.ctx.store, "demo").await.unwrap();
        rows.into_iter().map(|r| (r.id, r.state, r.why)).collect()
    }

    async fn cards(&self) -> Vec<CardRow> {
        self.kit.ctx.store.open_cards(self.kit.ctx.run_id).await.unwrap()
    }

    async fn said(&self, say: Say) {
        said(&self.kit.ctx, &say).await.unwrap();
    }
}

fn send_back(reasons: &[&str]) -> Value {
    json!({"decision": "send_back", "reasons": reasons})
}

/// A test for the first outcome of the command-line tool, and how that tool is built.
fn draft_of_find() -> Vec<(&'static str, String)> {
    let fault =
        |step: u32| json!({"name": format!("wrong-{step}"), "step": step, "says": format!("step {step} is wrong")});
    let about = json!({
        "run": "python3 \"$PROOF/find.py\"",
        "secs": 60,
        "names": [["The program at $TOOL"], ["dupes <folder>"], [], []],
        "pretend": {
            "env": {"TOOL": "$RUN/dupes"},
            "start": "sh \"$PROOF/small.sh\"",
            "ready": "test -x \"$RUN/dupes\"",
            "faults": [fault(1), fault(2), fault(3), fault(4)],
        },
    });
    let recipe = json!({
        "build": "sh ./build.sh", "build_secs": 600, "start_secs": 10, "env": {"TOOL": "$PWD/bin/dupes"},
    });
    vec![
        ("outcome-test/FIND/test.json", about.to_string()),
        ("outcome-test/FIND/recipe.json", recipe.to_string()),
        ("outcome-test/FIND/test/find.py", "import robot\n".into()),
        ("outcome-test/FIND/pretend/small.sh", "true\n".into()),
    ]
}

#[tokio::test]
async fn an_empty_repository_and_a_brief_come_to_a_list_a_test_and_a_first_piece_of_work() {
    let mut l = Loop::of_brief(brief("tool")).await;
    let (store, run) = (l.kit.ctx.store.clone(), l.kit.ctx.run_id);
    assert!(crate::run::prove::steers(&l.kit.ctx).await, "a brief steers before there is a list");
    assert!(l.look().await.is_empty(), "no planner is asked before there is a list");
    let task = l.reader().await.unwrap();
    assert_eq!((task.kind.as_str(), task.cluster.as_str(), task.priority.as_str()), ("research", "study", "path"));
    assert_eq!(task.data.files, ["outcome-list/**"]);
    let seen = shown(&store, "demo", run).await.unwrap().unwrap();
    assert_eq!((seen.state, seen.task.as_deref()), ("reading", Some(task.id.as_str())));
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(told.contains("[1] ") && told.contains("The repository holds nothing else yet"), "{told}");
    assert!(!told.contains("### Real servers"));
    let _boxes = with_boxes(&l.kit.ctx).await;
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(told.contains("### Real servers"), "what needs a whole one is a step like any other");
    let laid = write::lay(&l.kit.ctx, &task).await.unwrap();
    assert!(laid.len() == 1 && laid[0].contains("outcome-list"), "{laid:?}");

    // Code finds everything that is wrong at once, before anyone is asked to read it.
    let good = files_of("tool");
    let bad = with(good.clone(), "outcomes/FIND.json", |find| find["from"] = json!(["1-2", 9]));
    let bad = with(bad, "outcomes/FAST.json", |fast| fast["quotes"] = json!(["as fast as can be, please"]));
    let r = l.hand_in(&task, "c1", &bad).await;
    assert!(r.is_error && !r.end, "{}", r.content);
    for part in ["nothing comes of the lines 5", "`FAST`: the quote \"as fast as can be, please\" does not stand"] {
        assert!(r.content.contains(part), "{part}\n---\n{}", r.content);
    }
    assert_eq!(l.look_state().await.reading.unwrap().reviews, 0);

    // The auditor misses something. The controller stops: nothing of it is lost.
    l.auditor_says(send_back(&["line 6: no step has a link to a folder above, which would never end"]));
    let r = l.hand_in(&task, "c2", &good).await;
    assert!(r.is_error && r.content.contains("- line 6: no step has a link"), "{}", r.content);
    let read = l.kit.script.next_request().await;
    assert!(read.contains("**1. FIND** (journey)") && read.contains("dupes <folder> prints"), "{read}");
    l.restart();
    assert!(l.look().await.is_empty());
    assert_eq!(l.reader().await.map(|t| t.id), Some(task.id.clone()), "the same task goes on");
    assert_eq!(l.look_state().await.reading.unwrap().reviews, 1);
    assert!(rows(&store, "demo").await.unwrap().is_empty());

    l.auditor_says(json!({"decision": "approve"}));
    let better = with(good, "outcomes/SAFE.json", |safe| {
        safe["steps"][3]["says"] =
            json!("A link to the folder above does not make it go round, and nothing behind a link is listed");
    });
    let r = l.hand_in(&task, "c3", &better).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert_eq!(store.task(&task.id).await.unwrap().unwrap().state, TaskState::Merged);
    assert!(store.gate_rows(run, 10).await.unwrap().is_empty(), "it never reaches the merge gate");
    assert_eq!(l.git.files("main"), ["BRIEF.md"], "and nothing of it the product");
    let active = |id: &str| (id.to_owned(), OutcomeState::Active, String::new());
    assert_eq!(l.states().await, [active("FIND"), active("FORM"), active("SAFE"), active("FAST")]);
    assert_eq!(shown(&store, "demo", run).await.unwrap(), None);

    // The work on the first begins. It says how the product is built, so its test is written alone.
    assert!(l.look().await.is_empty());
    assert!(l.reader().await.is_none());
    let writers = l.writers().await;
    assert_eq!(writers.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["FIND"]);
    let cards = l.cards().await;
    assert_eq!(cards.len(), 1, "the brief leaves nothing open: {cards:?}");
    assert_eq!(cards[0].title, "Is this what you want built?");
    assert!(cards[0].details.starts_with("1. Someone lists the files in a folder that are the same\n2. "), "{cards:?}");
    let told = write::tell_writer(&l.kit.ctx, &writers[0].1).await.unwrap().unwrap();
    assert!(told.contains("the repository is empty: you decide") && told.contains("`BRIEF.md`"), "{told}");

    *l.bench.steps.lock().unwrap() = 4;
    let (_, caller) = l.writer("FIND").await;
    let main = l.git.rev("main").unwrap();
    let files = draft_of_find();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{}", writers[0].1.id), &files);
    *l.bench.notices.lock().unwrap() = vec![("wrong-1", 0), ("wrong-2", 1), ("wrong-3", 2), ("wrong-4", 3)];
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&caller, "c4", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);

    // Nothing is there yet, and that is where the first piece of work starts.
    *l.bench.unbuilt.lock().unwrap() = true;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["FIND"]);
    for part in [
        "The product did not start",
        "Nothing of the product is on main yet.",
        "- build: \"sh ./build.sh\"",
        "- setting `TOOL`: \"$PWD/bin/dupes\"",
        "so this is the first stone",
        "`ci.sh`",
        "What the owner wants is in `BRIEF.md`",
        "It uses: The program at $TOOL",
    ] {
        assert!(asked[0].text.contains(part), "{part}\n---\n{}", asked[0].text);
    }
    // Now that it is known how the product is built, the next tests are written side by side.
    let writers = l.writers().await;
    assert_eq!(writers.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["FORM", "SAFE", "FAST"]);
    assert!(!Place::of(&l.kit.ctx).await.unwrap().recipe.unwrap().build.is_empty());
}

#[tokio::test]
async fn a_list_that_was_agreed_on_is_kept_although_the_controller_stopped() {
    let mut l = Loop::of_brief(brief("firmware")).await;
    l.look().await;
    let task = l.reader().await.unwrap();
    l.auditor_says(send_back(&["line 8: how does it know the router?"]));
    let r = l.hand_in(&task, "c1", &files_of("firmware")).await;
    assert!(r.is_error, "{}", r.content);
    // It stopped after it wrote down what it keeps, and in the middle of doing so.
    let store = l.kit.ctx.store.clone();
    let mut look = l.look_state().await;
    assert!(keep_best(&mut look));
    save(&store, "demo", &look).await.unwrap();
    let first = &look.keeping.as_ref().unwrap().list.items[0];
    store.put_outcome("demo", &first.id, first.rank, first.data.clone()).await.unwrap();
    l.restart();
    l.look().await;
    let ids: Vec<String> = l.states().await.into_iter().map(|(id, ..)| id).collect();
    assert_eq!(ids, ["DROP", "PARTS", "HOLES", "TRIED", "NEXT", "STAYS", "READ"]);
    let look = l.look_state().await;
    assert_eq!((look.read, look.keeping, look.reading), (1, None, None));
    assert!(l.reader().await.is_none(), "nobody has to read the brief any more");
    assert_eq!(l.states().await[6].1, OutcomeState::Waits, "only a person can say it");
}

#[tokio::test]
async fn after_three_rounds_the_best_list_holds_and_the_owner_reads_what_is_open() {
    let mut l = Loop::of_brief(brief("tool")).await;
    l.look().await;
    let task = l.reader().await.unwrap();
    let good = files_of("tool");
    let named = |says: &str| with(good.clone(), "outcomes/FORM.json", |form| form["says"] = json!(says));
    for (n, (says, missed)) in [
        ("Another program reads the first try", vec!["one", "two"]),
        ("Another program reads the second try", vec!["the order of the groups"]),
        ("Another program reads the third try", vec!["one", "two", "three"]),
    ]
    .into_iter()
    .enumerate()
    {
        l.auditor_says(send_back(&missed));
        let r = l.hand_in(&task, &format!("c{n}"), &named(says)).await;
        assert_eq!((r.end, r.is_error), (n == 2, n < 2), "{}", r.content);
        l.kit.script.next_request().await;
    }
    assert_eq!(l.row("FORM").await.data.says, "Another program reads the second try");
    l.look().await;
    let cards = l.cards().await;
    assert!(cards[0].details.ends_with("still misses:\n- the order of the groups"), "{}", cards[0].details);
}

#[tokio::test]
async fn who_wants_to_see_the_list_first_gets_only_its_first_outcome_until_they_agree() {
    let mut l = Loop::of_brief(Brief { show_first: true, ..brief("shop") }).await;
    l.list_made(&files_of("shop")).await;
    let states = l.states().await;
    assert_eq!((states[0].0.as_str(), states[0].1), ("OPEN", OutcomeState::Active));
    for (id, state, why) in &states[1..] {
        let looks = id == "LOOKS";
        assert_eq!((*state, why.as_str()), (OutcomeState::Waits, if looks { WAITS_FOR_EYES } else { WAITS_FOR_YES }));
    }
    l.look().await;
    let cards = l.cards().await;
    let list = cards.iter().find(|c| c.title == "Is this what you want built?").unwrap();
    assert!(list.line.contains("Only the first is worked on until you say yes."), "{}", list.line);
    assert!(cards.iter().any(|c| c.title == "Do you ship outside the country?"), "{cards:?}");
    let options: Vec<CardOption> = serde_json::from_value(list.options.clone()).unwrap();
    assert!(options[0].recommended && options[0].action == Action::Brief { say: Say::Agree }, "{options:?}");

    l.said(Say::Agree).await;
    let states = l.states().await;
    assert!(states.iter().all(|(id, state, _)| *state == OutcomeState::Active || id == "LOOKS"), "{states:?}");
    // And back: what nobody has begun waits again.
    l.said(Say::Hold).await;
    assert_eq!(l.states().await[1].1, OutcomeState::Waits);
}

#[tokio::test]
async fn an_answer_changes_only_what_it_touches() {
    let mut l = Loop::of_brief(brief("firmware")).await;
    let files = files_of("firmware");
    l.list_made(&files).await;
    let guess = "Which image formats besides squashfs? Until the owner says otherwise: Only squashfs";
    assert_eq!(l.row("PARTS").await.data.assumed, [guess]);
    assert!(l.row("HOLES").await.data.assumed.is_empty());
    l.look().await;
    let asks = "Which image formats besides squashfs?";
    assert_eq!(l.cards().await.iter().filter(|c| c.title == asks).count(), 1);
    l.look().await;
    assert_eq!(l.cards().await.iter().filter(|c| c.title == asks).count(), 1, "asked once");
    assert_eq!(
        all_work(&l.kit.ctx, "x").await.unwrap(),
        Some(Err("DROP, PARTS, HOLES, TRIED, NEXT, STAYS, READ".into()))
    );

    // They answer otherwise than was taken for granted.
    l.said(Say::Answer { asks: asks.into(), option: 1 }).await;
    assert!(all_work(&l.kit.ctx, "x").await.unwrap().unwrap().unwrap_err().contains("does not follow"));
    l.look().await;
    let task = l.reader().await.unwrap();
    assert_eq!(shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap().state, "again");
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(told.contains("The owner says: Also ubifs and jffs2") && told.contains("It touches PARTS."), "{told}");

    let more = with(files, "rest.json", |rest| rest["questions"] = json!([]));
    let wrong = with(more.clone(), "outcomes/DROP.json", |drop| drop["says"] = json!("Something else altogether"));
    let r = l.hand_in(&task, "c1", &wrong).await;
    assert!(r.is_error && r.content.contains("`DROP`"), "what the answer does not touch stays: {}", r.content);
    // All have a test. The goals were entered by hand, and there a step names no door where it is seen from the
    // front: that asks the same.
    for mut row in l.kit.ctx.store.outcomes("demo").await.unwrap() {
        row.data.steps.iter_mut().filter(|s| s.door == "front").for_each(|s| s.door.clear());
        l.kit.ctx.store.put_outcome("demo", &row.id, row.rank, row.data).await.unwrap();
        l.kit.ctx.store.put_proof("demo", Some(&row.id), json!({"run": "x"}), "owner").await.unwrap();
    }
    let right = with(more, "outcomes/PARTS.json", |parts| {
        parts["steps"][0]["says"] = json!("For images in all three formats the report lists exactly their programs");
    });
    // It was for the owner's eyes before, in other words: the machine tries it from now on.
    let store = &l.kit.ctx.store;
    store.set_outcome_state("demo", "PARTS", OutcomeState::Waits, WAITS_FOR_EYES).await.unwrap();
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.hand_in(&task, "c2", &right).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert_eq!(l.row("PARTS").await.state, OutcomeState::Active);
    let tests = l.kit.ctx.store.proofs_now("demo").await.unwrap();
    assert!(!tests.contains_key("PARTS"), "its test asks for what it no longer says");
    assert!(tests.contains_key("DROP") && tests.contains_key("READ") && tests.len() == 6, "the others keep theirs");
    let parts = l.row("PARTS").await.data;
    assert!(parts.steps[0].says.starts_with("For images in all three formats"));
    assert_eq!(parts.assumed, ["Which image formats besides squashfs? The owner says: Also ubifs and jffs2"]);
    l.look().await;
    assert!(l.reader().await.is_none());
}

#[tokio::test]
async fn the_answer_that_was_taken_for_granted_changes_nothing_but_the_words() {
    let mut l = Loop::of_brief(brief("shop")).await;
    l.list_made(&files_of("shop")).await;
    l.look().await;
    l.said(Say::Answer { asks: "Do you ship outside the country?".into(), option: 0 }).await;
    let assumed = l.row("BUY").await.data.assumed;
    assert_eq!(assumed.len(), 1);
    assert!(assumed[0].contains("The owner says:"), "{assumed:?}");
    l.look().await;
    assert!(l.reader().await.is_none(), "the list says it already");
}

#[tokio::test]
async fn a_new_brief_is_read_again_and_an_outcome_it_no_longer_asks_for_goes() {
    let mut l = Loop::of_brief(brief("tool")).await;
    let files = files_of("tool");
    l.list_made(&files).await;
    let text = brief_of("tool").replace("On my 200 GB photo folder it must be clearly faster than fdupes.\n", "");
    let (store, repos) = (l.kit.ctx.store.clone(), &l.kit.ctx.repos);
    let new = brief::replace((&store, repos, None), "demo", &text, None).await.unwrap();
    assert_eq!(new.version, 2);
    assert_eq!(l.git.git(&["show", "main:BRIEF.md"]).trim(), text.trim());
    l.look().await;
    let task = l.reader().await.unwrap();
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(told.contains("Gone from the brief: \"On my 200 GB photo folder"), "{told}");
    // The lines after it have other numbers now, which the list in its folder has already.
    let given = Desk::of(&l.kit.ctx).await.unwrap().unwrap().held.unwrap().0.files();
    let mut less: Files = given.clone();
    less.remove("outcomes/FAST.json");
    // Nor may another go with it that the brief still asks for.
    let mut fewer = less.clone();
    fewer.remove("outcomes/SAFE.json");
    let r = l.hand_in(&task, "c0", &fewer).await;
    assert!(r.is_error && r.content.contains("`SAFE` is gone, but the owner still asks"), "{}", r.content);
    assert!(!r.content.contains("`FAST` is gone"), "{}", r.content);
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.hand_in(&task, "c1", &less).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    let ids: Vec<String> = l.states().await.into_iter().map(|(id, ..)| id).collect();
    assert_eq!(ids, ["FIND", "FORM", "SAFE"]);
    let told = store.recent_events(20).await.unwrap();
    assert!(told.iter().any(|e| e.title.ends_with("1 gone") && e.detail.starts_with("Gone: FAST: ")), "{told:?}");
}

#[tokio::test]
async fn three_readers_without_a_list_end_it_with_one_question() {
    let mut l = Loop::of_brief(brief("tool")).await;
    for n in 1..=TRIES {
        l.look().await;
        let task = l.reader().await.unwrap();
        let (_, caller) = l.give(&task).await;
        let why = json!({"outcome": "blocked", "reason": format!("it does not say what it is, says {n}")});
        assert!(l.finish(&caller, "c1", why).await.end);
    }
    l.look().await;
    l.look().await;
    assert!(l.reader().await.is_none());
    let cards = l.cards().await;
    assert_eq!(cards.len(), 1);
    assert!(cards[0].title.ends_with("Try again?") && cards[0].details.contains("says 3"), "{cards:?}");
    assert_eq!(shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap().state, "stuck");
    l.said(Say::Again).await;
    l.look().await;
    assert!(l.reader().await.is_some());
}

#[tokio::test]
async fn a_project_with_outcomes_or_with_neither_is_left_as_it_is() {
    // Neither outcomes nor a brief.
    let mut l = Loop::new(&[]).await;
    assert!(l.look().await.is_empty());
    assert!(l.reader().await.is_none() && !crate::run::prove::steers(&l.kit.ctx).await);
    assert_eq!(shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap(), None);

    // Outcomes the owner made by hand, and a brief that comes later: what they made is the list.
    let mut l = Loop::new(&["A"]).await;
    brief::keep(&l.kit.ctx.store, "demo", brief("shop")).await.unwrap();
    assert_eq!(asked_for(&l.look().await), ["A"]);
    assert!(l.reader().await.is_none() && l.cards().await.is_empty());
    assert_eq!(all_work(&l.kit.ctx, "x").await.unwrap(), Some(Err("A".into())));
}
