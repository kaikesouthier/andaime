//! More documents than one agent can join, and more open questions than are looked into at once.

use super::*;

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
