use super::recipe::MAX_START_SECS;
use super::*;
use andaime_store::{NewProofRun, OutcomeData, OutcomeStep, ProofResult};
use std::collections::BTreeMap;

fn service(name: &str) -> Service {
    Service { name: name.into(), start: "run".into(), ready: "true".into() }
}

fn good() -> Recipe {
    Recipe {
        build: "true".into(),
        build_secs: 10,
        start: vec![service("backend"), service("panel")],
        start_secs: 10,
        ..Recipe::default()
    }
}

#[test]
fn a_recipe_that_could_not_run_is_refused_with_the_reason() {
    assert_eq!(good().check(), Ok(()));
    let twice = Recipe { stand_ins: vec![service("panel")], ..good() };
    let odd = Recipe { start: vec![service("a b; rm")], ..good() };
    let path = Recipe { files: [("../x".to_owned(), String::new())].into(), ..good() };
    let hidden = Recipe { env: [("PATH".to_owned(), String::new())].into(), ..good() };
    let endless = Recipe { build_secs: 0, ..good() };
    let from = |name: &str, start: &str| Service { start: start.into(), ..service(name) };
    let played = Recipe { start: vec![from("panel", "exec python3 \"$PROOF/pretend.py\"")], ..good() };
    let alone = Recipe { stand_ins: vec![from("pay", "exec python3 \"$PROOF\"/pay.py")], ..good() };
    let early = Recipe { build: "go build -o ${RUN}/tool ./cmd".into(), ..good() };
    let slow = Recipe { start_secs: MAX_START_SECS + 1, ..good() };
    let needs = |name: &str| Recipe { packages: vec!["jq".into(), name.into()], ..good() };
    for (bad, why) in [
        (early, "`build` uses `$RUN`"),
        (played, "`panel` runs `$PROOF/pretend.py`, which is no file of the recipe"),
        (alone, "`pay` runs `$PROOF/pay.py`, which is no file of the recipe"),
        (twice, "twice"),
        (odd, "small letters"),
        (path, "plain relative"),
        (hidden, "PATH"),
        (endless, "build_secs"),
        (slow, "start_secs"),
        (needs("jq=1.6"), "`jq=1.6`"),
        (needs("-o=x"), "`-o=x`"),
        (needs("a; rm"), "`a; rm`"),
    ] {
        let said = bad.check().unwrap_err();
        assert!(said.contains(why), "{said}");
    }
    let whole = Recipe {
        stand_ins: vec![from("pay", "exec python3 \"$PROOF/pay.py\" \"$PROOF/site\" ${PROOF}/robot.py")],
        files: ["pay.py", "site/index.html"].map(|name| (name.to_owned(), String::new())).into(),
        ..good()
    };
    assert_eq!(whole.check(), Ok(()));
    let own = Recipe { build: "make DIR=\"$PWD/out\" $RUNNER".into(), ..good() };
    assert_eq!(own.check(), Ok(()), "other names are the project's own");
}

#[test]
fn a_proof_and_the_recipe_fit_into_one_command_together() {
    let files = |name: &str, n: usize| -> BTreeMap<String, String> { [(name.to_owned(), "x".repeat(n))].into() };
    let run = "python3 \"$PROOF/a.py\"".to_owned();
    let proof = Proof { run, files: files("a.py", 250 * 1024), secs: 60, ..Proof::default() };
    assert_eq!(proof.check(Some(&good())), Ok(()), "text packs well");
    let big = Recipe { files: files("b.py", 250 * 1024), ..good() };
    assert!(proof.check(Some(&big)).unwrap_err().contains("hold 512000 bytes"));
    // What cannot be packed is measured as it travels.
    let noise: String = (0..3000).map(|n| crate::run::repo::fingerprint(&n.to_string())).collect();
    let dense: BTreeMap<_, _> = (0..6).map(|n| (format!("{n}.txt"), format!("{n}{noise}"))).collect();
    assert!(Proof { files: dense, ..proof.clone() }.check(None).unwrap_err().contains("once they are packed"));
    assert!(Proof { run: " ".into(), ..proof.clone() }.check(None).unwrap_err().contains("`run` is empty"));
    let odd = Proof { through: vec!["mail".into()], ..proof.clone() };
    assert!(odd.check(Some(&good())).unwrap_err().contains("`mail`"));
    assert!(Proof { files: files(ROBOT, 1), ..proof }.check(None).unwrap_err().contains("the machine's own"));
}

#[test]
fn a_recipe_without_programs_needs_no_time_to_start_them() {
    let tool = Recipe { start: Vec::new(), start_secs: 0, ..good() };
    assert_eq!((tool.check(), tool.ready_secs()), (Ok(()), START_SECS));
}

#[test]
fn a_recipe_is_added_to_by_name_and_loses_a_program_or_all_of_them() {
    let pay = |start: &str| Service { start: start.into(), ..service("pay") };
    let more = Recipe {
        stand_ins: vec![pay("python3 \"$PROOF/pay.py\"")],
        files: [("pay.py".to_owned(), String::new())].into(),
        env: [("PAY_URL".to_owned(), "http://127.0.0.1:8910".to_owned())].into(),
        start_secs: 20,
        packages: vec!["python3-paramiko".into(), "jq".into()],
        ..Recipe::default()
    };
    let new = Recipe { packages: vec!["jq".into()], ..good() }.with(&more);
    assert_eq!(new.packages, ["jq", "python3-paramiko"]);
    assert_eq!(new.check(), Ok(()));
    assert_eq!((new.build.as_str(), new.build_secs, new.start_secs, new.start.len()), ("true", 10, 20, 2));
    let again = new.with(&Recipe { stand_ins: vec![pay("other")], ..Recipe::default() });
    assert_eq!((again.stand_ins.len(), again.stand_ins[0].start.as_str()), (1, "other"));
    assert_eq!(again.with(&Recipe::default()), again, "nothing said, nothing changed");

    assert!(new.without("pay").stand_ins.is_empty());
    assert_eq!(new.without("backend").start, [service("panel")]);
    let pretend = Pretend { start: "python3 p.py".into(), ready: "true".into(), ..Pretend::default() };
    let forgets = Fault { name: "forgets".into(), step: 2, says: "it forgets".into() };
    let small = new.pretending(&pretend, Some(&forgets));
    assert_eq!((small.go_on_to, new.pretending(&pretend, None).go_on_to), (2, 0));
    assert_eq!((small.start.len(), small.start[0].name.as_str()), (1, PRETEND));
    assert_eq!((small.start[0].start.as_str(), small.stand_ins.len()), ("export FAULT='forgets'\npython3 p.py", 1));
    assert_eq!(small.env, new.env, "the proof is not told");
    assert_eq!(small.played, ["backend", "panel"], "what it plays can be switched off");
}

#[test]
fn how_an_outcome_stands_is_read_from_its_last_run() {
    let step = OutcomeStep { says: "it opens".into(), ..OutcomeStep::default() };
    let data = OutcomeData {
        says: "it works".into(),
        kind: "journey".into(),
        steps: vec![step.clone(), step],
        ..OutcomeData::default()
    };
    assert_eq!(check_words(&data), Ok(()));
    let mut row = OutcomeRow {
        project: "p".into(),
        id: "A".into(),
        rank: 1,
        state: OutcomeState::Active,
        why: String::new(),
        data,
        best: 0,
        approach: 1,
        mark_at: 0,
        updated_at: 0,
    };
    let ran = |result, green| ProofRunRow {
        id: 1,
        at: 1,
        run: NewProofRun {
            project: "p".into(),
            outcome: "A".into(),
            proof: 1,
            recipe: 1,
            commit: "c".into(),
            worker: "w".into(),
            task: None,
            result,
            green,
            detail: String::new(),
            log: String::new(),
            began: 1,
            ms: 1,
        },
    };
    assert_eq!(standing(&row, None), Standing::Untested);
    assert_eq!(standing(&row, Some(&ran(ProofResult::NotStarted, 0))), Standing::ToDo);
    assert_eq!(standing(&row, Some(&ran(ProofResult::Green, 2))), Standing::Works);
    row.best = 2;
    assert_eq!(standing(&row, Some(&ran(ProofResult::Wrong, 1))), Standing::Broke);
    row.state = OutcomeState::Stuck;
    assert_eq!(standing(&row, Some(&ran(ProofResult::Wrong, 1))), Standing::Stuck);
    assert_eq!(standing(&row, Some(&ran(ProofResult::Green, 2))), Standing::Works, "it works after all");
}

#[test]
fn an_outcome_may_need_only_the_first_steps_of_another() {
    assert_eq!([needed("A2"), needed("A2:3")], [("A2", None), ("A2", Some(3))]);
    for odd in ["A2:0", "A2:x", "A2:"] {
        assert_eq!(needed(odd), (odd, None), "that is no outcome's id either");
    }
}

/// An outcome that needs `needs`, with a step for each of `steps`, which is what that one needs.
fn needing(needs: &[&str], steps: &[&[&str]]) -> OutcomeData {
    let list = |needs: &[&str]| -> Vec<String> { needs.iter().map(|n| (*n).to_owned()).collect() };
    let step = |needs: &&[&str]| OutcomeStep { says: "it opens".into(), needs: list(needs), ..Default::default() };
    OutcomeData {
        says: "it works".into(),
        kind: "journey".into(),
        needs: list(needs),
        steps: steps.iter().map(step).collect(),
        ..OutcomeData::default()
    }
}

#[test]
fn no_outcome_stands_on_itself() {
    let (a, b) = (needing(&[], &[&[], &["B:1"]]), needing(&["A:1"], &[&[], &[]]));
    let c = needing(&["A:1", "B:3"], &[&[]]);
    let mut all = BTreeMap::from([("A", &a), ("B", &b), ("C", &c)]);
    for (id, data) in &all {
        assert_eq!(unfit(id, data, &all), Vec::<String>::new(), "A's second step stands on B, and B on A's first");
    }
    let back = needing(&["C:1"], &[&[], &[]]);
    all.insert("A", &back);
    assert_eq!(unfit("C", &c, &all), ["it needs itself in the end: C needs A needs C"]);
    let late = needing(&[], &[&[], &["B"]]);
    all.insert("A", &late);
    let whole = needing(&["A"], &[&[]]);
    assert_eq!(unfit("B", &whole, &all), ["it needs itself in the end: B needs A needs B"]);
    for odd in [needing(&["A:x"], &[&[]]), needing(&[], &[&["A:x"]])] {
        assert_eq!(unfit("C", &odd, &all), ["it needs `A:x`, which is no other outcome of the project"]);
    }
    let own = needing(&[], &[&[], &["C:1"]]);
    assert_eq!(unfit("C", &own, &all), ["it needs `C:1`, which is no other outcome of the project"]);
}

#[test]
fn ids_are_short_and_plain() {
    assert!(valid_id("A1") && valid_id("sign-up_2"));
    assert!(!valid_id("") && !valid_id("a b") && !valid_id("a/b") && !valid_id(&"x".repeat(25)));
}
