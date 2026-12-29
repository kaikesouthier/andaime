//! A wave that somebody made by hand, and a plan that was there before the machine looked.

use super::*;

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
    l.lands(&open[0], &format!("{THEIRS}\n{FORM}")).await;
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
