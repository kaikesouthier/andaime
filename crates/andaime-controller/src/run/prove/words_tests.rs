use super::*;
use andaime_store::{NewProofRun, OutcomeData, OutcomeState, OutcomeStep, TaskData};
use serde_json::json;

fn row() -> OutcomeRow {
    let step = |says: &str, door: &str, after_restart| OutcomeStep {
        says: says.into(),
        names: if door == "front" { vec!["the page /signup".into()] } else { Vec::new() },
        door: door.into(),
        after_restart,
        ..OutcomeStep::default()
    };
    OutcomeRow {
        project: "p".into(),
        id: "A1".into(),
        rank: 1,
        state: OutcomeState::Active,
        why: String::new(),
        data: OutcomeData {
            says: "A visitor makes an account".into(),
            kind: "journey".into(),
            stand_ins: vec!["Proxmox".into()],
            steps: vec![
                step("The page opens.", "front", false),
                step("The account is made", "second", false),
                step("They are still signed in", "front", true),
            ],
            ..OutcomeData::default()
        },
        best: 1,
        approach: 1,
        mark_at: 0,
        updated_at: 0,
    }
}

fn ran(result: ProofResult, green: u32) -> ProofRunRow {
    ProofRunRow {
        id: 1,
        at: 1,
        run: NewProofRun {
            project: "p".into(),
            outcome: "A1".into(),
            proof: 1,
            recipe: 1,
            commit: "0123456789".into(),
            worker: "w".into(),
            task: None,
            result,
            green,
            detail: "the answer was 404\n# Not a heading".into(),
            log: "--- backend ---\nGET /signup 404".into(),
            began: 1,
            ms: 1,
        },
    }
}

fn slice(id: &str, state: TaskState) -> TaskRow {
    TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "web".into(),
        title: "Connect the page".into(),
        kind: "build".into(),
        priority: "path".into(),
        state,
        owner: None,
        updated_at: 1,
        deps: Vec::new(),
        data: TaskData {
            result: Some(json!({"done": "the form posts\nnow", "next": "the session is lost"})),
            ..TaskData::default()
        },
    }
}

#[test]
fn a_piece_of_work_says_what_works_what_happened_and_to_look_for_the_cause() {
    let (row, last) = (row(), ran(ProofResult::Wrong, 1));
    let earlier = [slice("T-1", TaskState::Merged), slice("T-2", TaskState::Replaced)];
    let told = Told { place: &Place::default(), row: &row, last: Some(&last), earlier: &earlier, step: None };
    assert_eq!(told.title(), "A1 step 2: The account is made");
    let text = format!("{}{}", told.for_piece(None), told.for_builder(3));
    for part in [
        "1. [works] The page opens. It uses: the page /signup",
        "2. [does not work] The account is made\n",
        "3. [not reached] They are still signed in (after the whole product was restarted)",
        "Step 2 was carried out, and its result is wrong, on 0123456.",
        "    | the answer was 404\n    | # Not a heading",
        "    | GET /signup 404",
        "- T-1 (merged) \"Connect the page\"; done: \"the form posts\\nnow\"; left to do: \"the session is lost\"",
        "- T-2 (given up)",
        "step 2 of the outcome A1 works on the finished product",
        "Nobody has looked for the cause yet",
    ] {
        assert!(text.contains(part), "{part}\nis missing from:\n{text}");
    }
    assert!(!text.contains("another way"), "the first approach goes on");
    assert!(!text.contains("The owner decided"));
    let mut answered = row.clone();
    answered.data.answer = "Starter costs 5 euro.\n# And 30 real".into();
    let told = Told { place: &Place::default(), row: &answered, last: Some(&last), earlier: &[], step: None };
    for text in [told.for_builder(3), told.for_auditor()] {
        assert!(text.contains("this holds:\n\n    | Starter costs 5 euro.\n    | # And 30 real\n"), "{text}");
    }
    let again = OutcomeRow { approach: 2, ..row.clone() };
    assert!(
        Told { place: &Place::default(), row: &again, last: Some(&last), earlier: &[], step: None }
            .for_piece(None)
            .contains("another way")
    );
}

/// Seen live: servers were made in the background for customers, and at once for the stand-in, so that the
/// machine found an address where a customer finds none.
#[test]
fn a_product_treats_a_stand_in_like_the_real_service() {
    let mut row = row();
    let (last, place) = (ran(ProofResult::Wrong, 1), Place::default());
    for (stand_ins, there) in [(vec![], false), (vec!["Proxmox".to_owned()], true)] {
        row.data.stand_ins = stand_ins;
        let told = Told { place: &place, row: &row, last: Some(&last), earlier: &[], step: None };
        assert_eq!(told.for_piece(None).contains("never looks which of the two it has"), there);
        assert!(told.for_auditor().contains("whether it has a stand-in or the real service"));
    }
}

#[test]
fn what_is_broken_below_an_outcome_is_nobodys_fault_who_works_on_it() {
    let mut row = row();
    row.id = "A2".into();
    row.data.steps[1].needs = vec!["A1:2".into()];
    let below = OutcomeRow { best: 2, ..self::row() };
    let place = |green| Place {
        fallen: Fallen::of(&below, Some(&ran(ProofResult::Wrong, green))).into_iter().collect(),
        ..Place::default()
    };
    let last = ran(ProofResult::Wrong, 0);
    let (whole, broken) = (place(2), place(1));
    let told = |place| Told { place, row: &row, last: Some(&last), earlier: &[], step: None };
    assert_eq!((told(&whole).next_step(), told(&broken).next_step()), (1, 2), "the run stopped below it");
    let auditor = told(&broken).for_auditor();
    assert!(
        auditor.contains("A1 (\"A visitor makes an account\", which stops at step 2), which is broken"),
        "{auditor}"
    );
    assert!(told(&broken).for_builder(3).contains("begins with \"The test is wrong:\""));
    assert!(!told(&whole).for_auditor().contains("broken on main"));
    let done = ran(ProofResult::Wrong, 2);
    assert!(!told(&broken).for_prover(&done, 3).contains("broken on main"), "its step works: nothing was in the way");
}

#[test]
fn a_builder_is_told_to_prove_it_and_an_auditor_what_the_proof_said() {
    let row = row();
    let told = Told { place: &Place::default(), row: &row, last: None, earlier: &[], step: None };
    let text = told.for_builder(6);
    assert!(text.contains("you get 6 runs") && text.contains("It was not tried yet."), "{text}");
    assert!(text.contains("1. [not tried yet]") && !text.contains("Work on it so far"), "{text}");
    assert!(!text.contains("second"), "how a step is checked stays with the machine: {text}");
    assert!(told.tried(None, &[]).contains("not tried on this work"));
    let green = ran(ProofResult::Green, 3);
    assert!(told.tried(Some(&green), &[]).contains("on this very work. Every step worked."));
    assert_eq!(
        Told { place: &Place::default(), row: &row, last: Some(&green), earlier: &[], step: None }.next_step(),
        3,
        "never past the last step"
    );
}

/// An auditor that does not know why the work was asked for, or how the product is started, sends
/// back what the outcome needs.
#[test]
fn an_auditor_knows_what_failed_before_and_how_the_product_is_started() {
    let recipe = Recipe { build: "make product".into(), ..Recipe::default() };
    let (row, place) = (row(), Place { recipe: Some(recipe), ..Place::default() });
    let mut last = ran(ProofResult::Wrong, 1);
    last.run.log = format!("OLDEST{}", "x".repeat(LOG_CHARS));
    let told = Told { place: &place, row: &row, last: Some(&last), earlier: &[], step: None };
    assert!(told.for_auditor().contains("- build: \"make product\""), "{}", told.for_auditor());
    let own = |id: i64, commit: &str| {
        let mut run = ran(ProofResult::NotStarted, 0);
        (run.id, run.run.commit) = (id, commit.into());
        run
    };
    let (third, second, first) = (own(4, "cccccccc"), own(3, "bbbbbbbb"), own(2, "aaaaaaaa"));
    let text = told.tried(None, &[&third, &second, &first]);
    for part in ["not tried on this work", "The last try, on main", "Step 2 was carried out", "the answer was 404"] {
        assert!(text.contains(part), "{part} is missing from {text}");
    }
    assert!(text.contains("did not start, on ccccccc.") && text.contains("on bbbbbbb.") && !text.contains("aaaaaaa"));
    assert!(!text.contains("OLDEST") && text.chars().count() < 5_000, "it is cut to what the auditor has room for");
}
