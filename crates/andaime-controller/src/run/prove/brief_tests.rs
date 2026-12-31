use super::super::{Fault, Pretend, Proof, Service};
use super::writer::GOAL_CHARS;
use super::*;
use crate::run::prove::draft::Draft;
use crate::run::prove::words::Place;
use andaime_store::{OutcomeState, OutcomeStep};

fn row() -> OutcomeRow {
    OutcomeRow {
        project: "p".into(),
        id: "A2".into(),
        rank: 2,
        state: OutcomeState::Active,
        why: String::new(),
        data: OutcomeData {
            says: "They add credit once".into(),
            kind: "journey".into(),
            source: "\"pay with bitcoin\"".into(),
            stand_ins: vec!["BTCPay".into()],
            answer: "At least 5 euro.".into(),
            steps: vec![
                OutcomeStep { says: "They pay".into(), ..OutcomeStep::default() },
                OutcomeStep {
                    says: "It is there".into(),
                    door: "second".into(),
                    after_restart: true,
                    ..OutcomeStep::default()
                },
            ],
            ..OutcomeData::default()
        },
        best: 0,
        approach: 1,
        mark_at: 0,
        updated_at: 0,
    }
}

#[test]
fn the_writer_is_told_the_words_the_folder_and_how_it_is_judged() {
    let recipe = Recipe { start: vec![Service { name: "backend".into(), ..Service::default() }], ..Recipe::default() };
    let told = for_writer(
        &row(),
        &Place { recipe: Some(recipe), ..Place::default() },
        &["A1".into()],
        "A host.",
        (Some(Mend { said: "no answer\nto step 2", wrong: &[], starts: false, anew: None }), None),
    );
    // Its reader has little room, and reads robot.py and the project after it.
    assert!(told.chars().count() < 9_050, "{} characters", told.chars().count());
    assert!(!told.contains(GOAL_FILE), "{told}");
    for part in [
        "**A2: They add credit once**",
        "2. It is there (after the whole product was restarted) (asked behind the product's back",
        "each played by a stand-in: BTCPay",
        "this holds: At least 5 euro.",
        "`outcome-test/A2/`",
        "its own programs: `backend`; stand-ins: none",
        "the tests of A1",
        "\"run\": \"python3 \\\"$PROOF/a2.py\\\"\"",
        "    | no answer\n    | to step 2",
        "Call `try_test`",
        "only a test would use",
        "`stand-ins/bin/`, first in `PATH`",
        "### The project's goal\n\nA host.",
    ] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    let first = for_writer(&row(), &Place::default(), &[], "", (None, None));
    assert!(first.contains("There is no recipe yet") && !first.contains("The project's goal"), "{first}");
    let goal = for_writer(&row(), &Place::default(), &[], &"A host. ".repeat(900), (None, None));
    assert!(goal.contains("- `given/goal.md`: the project's goal, whole."), "{goal}");
    assert!(goal.chars().count() < first.chars().count() + GOAL_CHARS + 120, "only its start is shown: {goal}");
    let bare = Place { bare: true, brief: true, ..Place::default() };
    let stone = for_writer(&row(), &bare, &[], &"A host. ".repeat(900), (None, None));
    assert!(stone.contains("you decide how this product will be built") && stone.contains("- `BRIEF.md`"), "{stone}");
    assert!(!stone.contains("find out from the repository") && !stone.contains(GOAL_FILE), "{stone}");
    assert!(!stone.contains("whole machine"), "{stone}");
    let machines = Place { machines: vec!["BOX_URL".into()], ..Place::default() };
    let told = for_writer(&row(), &machines, &[], "", (None, None));
    for part in ["at the address in `$BOX_URL`", "### A whole machine", "`robot.place(\"BOX_URL\")` gives"] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
}

#[test]
fn the_reviewer_reads_the_names_what_changes_and_every_file() {
    let file = |name: &str| [(name.to_owned(), format!("# {name}\n"))].into();
    let draft = Draft {
        proof: Proof {
            run: "python3 a2.py".into(),
            files: file("a2.py"),
            secs: 60,
            env: [("PAY".to_owned(), "$REAL_PAY".to_owned())].into(),
            through: vec!["pay".into()],
            pretend: Some(Pretend { files: file("small.py"), faults: vec![Fault::default()], ..Pretend::default() }),
        },
        more: Recipe { files: file("pay.py"), env: [("PAY".to_owned(), "x".to_owned())].into(), ..Recipe::default() },
        names: vec![vec!["Page /credit".into()], vec![]],
        not_here: Vec::new(),
        installs: false,
    };
    let told =
        for_reviewer(&row(), &draft, (None, &[]), ("- [ok] the good pretend product: every step works\n", &[], ""));
    for part in [
        "1. They pay. Names: Page /credit",
        "\"PAY\": \"x\"",
        "cannot work without: pay.",
        "only by the names: `{\"PAY\":\"$REAL_PAY\"}`",
        "- [ok] the good pretend product",
        "`test/a2.py`:\n\n~~~~\n# a2.py\n~~~~",
        "`stand-ins/pay.py`:",
        "`pretend/small.py`:",
    ] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    assert!(!told.contains("\"files\"") && !told.contains("\"build\""), "only what changes: {told}");
    assert!(!told.contains("a whole machine"), "{told}");
    let machines = ["BOX_URL".to_owned()];
    let told = for_reviewer(&row(), &draft, (None, &machines), ("- [ok] all\n", &[], "all of it"));
    assert!(!told.contains("sent back before") && !told.contains("all of it"), "{told}");
    let again = for_reviewer(&row(), &draft, (None, &[]), ("", &["/credit is not there"], "Nobody built it yet.\nSo?"));
    assert!(again.contains("- /credit is not there\n\nIts writer says now:\n\n> Nobody built it yet.\n> So?\n\nWhere"));
    assert!(told.contains("- **It only plays a whole machine**: `$BOX_URL` gives every test real ones"), "{told}");
    assert!(told.contains("never that such a step gives up (`Later`)"), "{told}");
}
