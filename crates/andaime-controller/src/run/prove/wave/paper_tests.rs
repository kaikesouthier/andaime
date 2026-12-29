use super::*;

const DOC: &str = "# Speed\n\nIn short: fast.\n\n## Decisions\n\n- **Stream it**: files are large. (measured)\n\n\
                       ## Not found\n\nNone.\n\n## Open questions\n\n- How large do the largest images get,\n  and who \
                       has some?\n- Which mirror allows 10 requests a second?\n";

#[test]
fn a_document_has_its_parts_and_its_open_questions_are_read() {
    assert_eq!(
        read_doc(DOC).unwrap(),
        ["How large do the largest images get, and who has some?", "Which mirror allows 10 requests a second?"]
    );
    let none = DOC.split("- How").next().unwrap().to_owned();
    assert_eq!(read_doc(&format!("{none}None.\n")), Ok(vec![]));
    assert_eq!(read_doc(&format!("{none}- None\n")), Ok(vec![]));
    let faults = read_doc(&none).unwrap_err();
    assert!(faults.len() == 1 && faults[0].contains("`## Open questions` is missing or empty"), "{faults:?}");
    assert_eq!(read_doc("no title\n").unwrap_err().len(), 4);
    let long = format!("{DOC}- Three?\n- Four?\n{}", "- And a long one?\n".repeat(5_000));
    assert_eq!(read_doc(&long).unwrap().len(), 5_004, "nobody is made to leave something out");
}

#[test]
fn a_long_file_is_no_fault_but_its_writer_hears_that_it_can_be_parted() {
    let files = |chars| [("docs/plan/data.md".to_owned(), chars), ("docs/plan/data/log.md".to_owned(), 10)];
    assert_eq!(remark(&files(READABLE), "docs/plan/data"), None);
    let said = remark(&files(READABLE + 1), "docs/plan/data").unwrap();
    for part in ["`docs/plan/data.md` has 12001 characters", "Leave nothing out", "it is taken as it is"] {
        assert!(said.contains(part) && !said.contains("log.md"), "{said}");
    }
}

#[test]
fn a_part_and_the_map_of_all_parts_have_a_form_too() {
    let filled = |parts: &[&str]| parts.iter().map(|p| format!("\n## {p}\n\nNone.\n")).collect::<String>();
    assert_eq!(read_part(&format!("# Building\n{}", filled(&PART_PARTS))), Ok(()));
    assert_eq!(read_part("# Building\n").unwrap_err().len(), 5);
    let map = format!("# Map\n{}", filled(&MAP_PARTS));
    let faults = read_plan(&map, true).unwrap_err();
    assert!(faults.len() == 1 && faults[0].contains("its folder and its file in `docs/parts/`"), "{faults:?}");
    let table = "| part | folder | file |\n|---|---|---|\n| core | `src/core/` | `docs/parts/building.md` |";
    assert_eq!(read_plan(&map.replacen("None.", table, 1), true), Ok(vec![]));
}

const PLAN_TEXT: &str = "# Plan\n\n## Decisions\n\n- One binary.\n\n## How it starts\n\n```json\n{\"build\": \
                             \"make\"}\n```\n\n## Parts\n\n### core: `core/`\n\nFirst slice: it finds.\n\n## \
                             Order\n\n1. Core\n\n## For the owner\n\n";

#[test]
fn what_the_plan_asks_the_owner_becomes_questions_with_answers() {
    let read_plan = |text: &str| read_plan(text, false);
    assert_eq!(read_plan(&format!("{PLAN_TEXT}None.\n")), Ok(vec![]));
    let asks = "### Which devices come first?\n\nRouters are easier to get.\n\n- Routers: most samples are there\n\
                    - **Cameras**: more people are hit\n";
    let read = read_plan(&format!("{PLAN_TEXT}{asks}")).unwrap();
    let way = |label: &str, means: &str| Way { label: label.into(), means: means.into() };
    assert_eq!(
        read,
        [Ask {
            asks: "Which devices come first?".into(),
            about: "Routers are easier to get.".into(),
            ways: vec![way("Routers", "most samples are there"), way("Cameras", "more people are hit")],
        }]
    );
    let faults = read_plan(&format!("{PLAN_TEXT}### Which?\n\n- Only this\n")).unwrap_err();
    assert!(faults.len() == 1 && faults[0].contains("two or three answers"), "{faults:?}");
    let faults = read_plan(&format!("{PLAN_TEXT}Shall we sell it?\n")).unwrap_err();
    assert!(faults[0].contains("begins with a line `### the question`"), "{faults:?}");
    let faults = read_plan(&format!("{PLAN_TEXT}{}", asks.repeat(4))).unwrap_err();
    assert!(faults[0].contains("4 questions"), "{faults:?}");
}

#[test]
fn the_plan_says_once_how_the_product_starts() {
    let with = |block: &str| read_start(&format!("# P\n\n## How it starts\n\nSo.\n\n```json\n{block}\n```\n"));
    let recipe = with(
        r#"{"build": "make", "start": [{"name": "app", "start": "run", "ready": "true"}],
                              "env": {"PORT": "8080"}}"#,
    );
    let recipe = recipe.unwrap().unwrap();
    assert_eq!((recipe.build_secs, recipe.start_secs, recipe.start.len()), (BUILD_SECS, START_SECS, 1));
    assert_eq!(read_start("# P\n\n## Parts\n"), None);
    assert!(with("{").unwrap().is_err() && with("{}").unwrap().unwrap_err().contains("`build` is empty"));
    let own = with(r#"{"build": "true", "stand_ins": [{"name": "mail", "start": "x", "ready": "y"}]}"#);
    assert!(own.unwrap().unwrap_err().contains("those who write the tests make them"));
    assert_eq!(read_form(PLAN_TEXT), Ok(()));
    let faults = read_form(&PLAN_TEXT.replace("```json", "```")).unwrap_err();
    assert!(faults.len() == 1 && faults[0].contains("with a block that begins"), "{faults:?}");
    let faults = read_form("# P\n\nWords.\n").unwrap_err();
    assert!(faults[0].contains("no `## How it starts`") && faults[1].contains("has no parts"), "{faults:?}");
}

#[test]
fn the_first_slice_is_cut_by_the_parts_of_the_plan() {
    let read = |parts: &str| read_slices(&format!("# P\n\n## Parts\n\n{parts}\n## Order\n\n1. All\n"));
    let slices = read(
        "They fit together.\n\n### core: `core/`, `ci/`\n\nIt counts.\n\nFirst slice: the frame, and one \
             account.\n\n### The **panel**: `web/`\n\n- First slice: `web/sign/`: the page to sign in\n- **First \
             slice:** `web/list/`: the empty list\n\n### billing: `bill/`\n\nFirst slice: none\n",
    );
    let slice = |part: &str, folders: &[&str], says: &str| Slice {
        part: part.into(),
        folders: folders.iter().map(|f| (*f).to_owned()).collect(),
        says: says.into(),
    };
    assert_eq!(
        slices.unwrap(),
        [
            slice("core", &["core/", "ci/"], "the frame, and one account."),
            slice("The panel", &["web/sign/"], "`web/sign/`: the page to sign in"),
            slice("The panel", &["web/list/"], "`web/list/`: the empty list"),
        ]
    );
    let faults = |parts: &str| read(parts).unwrap_err().join("\n");
    assert!(faults("- `core`: finds.\n").contains("has no parts"));
    assert!(faults("### core\n\nFirst slice: all\n").contains("names no folder"));
    assert!(faults("### core: `core/`\n\nIt counts.\n").contains("what the first slice needs"));
    assert!(faults("### a: `../x/`\n\nFirst slice: all\n").contains("no folder of the repository"));
    let twice = "### a: `a/`\n\nFirst slice: x\n\n### b: `a/b/`\n\nFirst slice: y\n";
    assert!(faults(twice).contains("in one folder"));

    // The map of a plan in several files says it in its table.
    let table = "| Part | Folder | Its file | First slice |\n|---|:--|---|---|\n| **Core**, counts | `core/`, ci | \
                     `docs/parts/core.md` | the frame |\n| Panel | web/list/** | `docs/parts/web.md` | the empty list \
                     |\n| Bills | `bill/` | `docs/parts/web.md` | None. |\n";
    assert_eq!(
        read(table).unwrap(),
        [slice("Core, counts", &["core/", "ci/"], "the frame"), slice("Panel", &["web/list/"], "the empty list")]
    );
    assert!(faults(&table.replace("First slice", "When")).contains("a column `First slice`"));
    assert!(faults(&table.replace("web/list/**", "")).contains("\"Panel\" names no folder"));
    assert!(faults(&table.replace("web/list/**", "core/x")).contains("in one folder"));
}

#[test]
fn what_a_plan_leaves_open_is_read_in_any_form() {
    let text = "# Plan\n\n## 7. Open questions\n\nSomebody looks into these.\n\n### The scanner\n\n1. Which **mirror** \
                    has old\n   images?\n- None\n- What it may cost (the owner decides)\n\n```\n# a remark\n```\n\n\
                    ## Order\n\n- Core\n\n### Open questions for the owner\n\n- Its name?\n";
    assert_eq!(open_of_plan(text), ["Which mirror has old images?"]);
    assert_eq!(open_of_plan(&format!("## Open questions\n{}", "- A?\n".repeat(30))).len(), 30);
    assert_eq!(open_of_plan("## Open questions\n\nNone.\n"), Vec::<String>::new());
    assert_eq!(read_any_plan("# Any\n\nWords.\n"), Ok(vec![]));
    assert!(read_any_plan("Words.\n").is_err());
}

#[test]
fn a_question_is_known_again_and_gets_a_file_of_its_own() {
    let one = "How many firmware images does the vendor publish?";
    assert!(same(one, "Does the vendor publish many firmware images?"));
    assert!(!same(one, "Which licence do the firmware tools have?"));
    assert!(!same("", ""));
    assert_eq!(file_for(one, &|_| false), "docs/research/q-firmware-images-vendor-publish.md");
    assert_eq!(
        file_for(one, &|f| f == "docs/research/q-firmware-images-vendor-publish.md"),
        "docs/research/q-firmware-images-vendor-publish-2.md"
    );
    assert_eq!(file_for("¿…?", &|_| false), "docs/research/q-question.md");
}
