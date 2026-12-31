use super::need::{APPROACHES, MORE_TRIES, Need, Room, need};
use super::*;
use crate::run::prove::Proof;
use crate::run::prove::wave::Ground;
use andaime_store::{NewProofRun, OutcomeData, ProofResult, TaskData, TaskState};

const ROOM: Room = Room { tries: TRIES, approaches: APPROACHES };

fn row(approach: u32, mark_at: i64) -> OutcomeRow {
    OutcomeRow {
        project: "p".into(),
        id: "A".into(),
        rank: 1,
        state: OutcomeState::Active,
        why: String::new(),
        data: OutcomeData::default(),
        best: 0,
        approach,
        mark_at,
        updated_at: 0,
    }
}

fn ran(commit: &str, began: i64) -> ProofRunRow {
    ProofRunRow {
        id: 1,
        at: began + 1,
        run: NewProofRun {
            project: "p".into(),
            outcome: "A".into(),
            proof: 1,
            recipe: 1,
            commit: commit.into(),
            worker: "w".into(),
            task: None,
            result: ProofResult::Wrong,
            green: 0,
            detail: String::new(),
            log: String::new(),
            began,
            ms: 1,
        },
    }
}

fn task(id: &str, state: TaskState, at: i64, root: Option<&str>) -> TaskRow {
    TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "web".into(),
        title: String::new(),
        kind: "build".into(),
        priority: "path".into(),
        state,
        owner: None,
        updated_at: at,
        deps: Vec::new(),
        data: TaskData { lineage_root: root.map(str::to_owned), ..TaskData::default() },
    }
}

#[test]
fn what_a_step_showed_holds_with_a_new_recipe_and_what_did_not_start_is_tried_again() {
    for (result, with_a_new_one) in [
        (ProofResult::Wrong, true),
        (ProofResult::CouldNotAct, true),
        (ProofResult::Broken, false),
        (ProofResult::NotStarted, false),
        (ProofResult::Green, false),
    ] {
        let run = NewProofRun { result, ..ran("c1", 1).run };
        assert_eq!((holds(&run, 1, 1), holds(&run, 2, 1)), (true, with_a_new_one), "{result}");
        assert!(!holds(&run, 1, 2), "another test asks something else");
    }
    // A build that did not end in time says nothing, not even with the recipe it ran with.
    let timed_out = NewProofRun { result: ProofResult::TimedOut, ..ran("c1", 1).run };
    assert!(!holds(&timed_out, 1, 1) && !holds(&timed_out, 1, 2));
    // Runs stored before a build timeout had a result of its own say nothing either.
    let legacy = NewProofRun {
        result: ProofResult::NotStarted,
        detail: "The product could not be built: the build was not done after 600 s.".into(),
        ..ran("c1", 1).run
    };
    assert!(!holds(&legacy, 1, 1), "a cached build timeout is no answer");
}

#[test]
fn one_piece_of_work_at_a_time_and_the_last_one_is_tried_first() {
    let (row, last) = (row(1, 0), ran("c1", 50));
    assert_eq!(need(&row, &last, &[], "c1", ROOM), Need::Slice);
    assert_eq!(need(&row, &last, &[task("T-1", TaskState::Paused, 60, None)], "c1", ROOM), Need::Wait);
    let merged = [task("T-1", TaskState::Merged, 60, None)];
    assert_eq!(need(&row, &last, &merged, "c2", ROOM), Need::Wait, "main was not tried since");
    assert_eq!(need(&row, &last, &merged, "c1", ROOM), Need::Slice, "what was tried has it");
    assert_eq!(need(&row, &ran("c2", 70), &merged, "c3", ROOM), Need::Slice, "other work landed after it was tried");
}

#[test]
fn a_plan_makes_it_wide_as_far_as_main_carries_it() {
    let width = |ground, team, crowded| Width { planned: ground != Ground::Unplanned, ground, team, crowded };
    let at = |w: Width| [0, 1, 5].map(|works| w.outcomes(works));
    assert_eq!(at(width(Ground::Unplanned, 24, false)), [1, 24, 24], "as every project went before");
    assert_eq!(at(width(Ground::Unplanned, 10, true)), [1, 24, 24]);
    assert_eq!(at(width(Ground::Unplanned, 128, false)), [1, 128, 128]);
    assert_eq!(at(width(Ground::Slice, 128, false)), [0, 0, 0]);
    assert_eq!(at(width(Ground::There, 10, false)), [8, 24, 24]);
    assert_eq!(at(width(Ground::There, 128, false)), [64, 128, 128]);
    assert_eq!(at(width(Ground::There, 30, true)), [8, 15, 15], "much is sent back");
    let tests = |ground, team| width(ground, team, false).tests(4);
    assert_eq!((tests(Ground::Slice, 128), tests(Ground::There, 64), tests(Ground::There, 8)), (32, 16, 4));
}

#[test]
fn three_tries_change_the_approach_and_three_more_end_it() {
    let last = ran("c1", 100);
    let mut tasks = vec![
        task("T-1", TaskState::Merged, 10, None),
        // One piece of work that was split counts once.
        task("T-2", TaskState::Replaced, 20, None),
        task("T-3", TaskState::Merged, 21, Some("T-2")),
        task("T-4", TaskState::Merged, 22, Some("T-2")),
    ];
    assert_eq!(tries(&row(1, 0), &tasks), 2);
    assert_eq!(need(&row(1, 0), &last, &tasks, "c1", ROOM), Need::Slice);
    tasks.push(task("T-5", TaskState::Merged, 30, None));
    assert_eq!(need(&row(1, 0), &last, &tasks, "c1", ROOM), Need::Another);
    assert_eq!(need(&row(2, 30), &last, &tasks, "c1", ROOM), Need::Slice, "the count starts over with the approach");
    assert_eq!(need(&row(2, 0), &last, &tasks, "c1", ROOM), Need::Stuck);
}

#[test]
fn work_that_gets_further_and_what_others_wait_for_have_more_room() {
    let case = |id: &str, needs: &[&str], green: u32| {
        let step = || andaime_store::OutcomeStep::default();
        let words = OutcomeData {
            needs: needs.iter().map(|n| (*n).to_owned()).collect(),
            steps: vec![step(), step()],
            ..OutcomeData::default()
        };
        let mut last = ran("c1", 1);
        last.run.green = green;
        if green == 2 {
            last.run.result = ProofResult::Green;
        }
        let row = OutcomeRow { id: id.into(), data: words, ..row(1, 0) };
        Case { row, last: Some(last), version: 1, proof: Proof::default() }
    };
    let room = |cases: &[Case], runs: &[ProofRunRow]| {
        let room = Room::of(&cases[0].row, runs, cases);
        (room.tries, room.approaches)
    };
    assert_eq!(room(&[case("A", &[], 0), case("B", &[], 0)], &[]), (TRIES, APPROACHES));
    for need in ["A", "A:1"] {
        assert_eq!(room(&[case("A", &[], 0), case("B", &[need], 0)], &[]), (TRIES, APPROACHES_WAITED_FOR));
    }
    assert_eq!(room(&[case("A", &[], 1), case("B", &["A:1"], 0)], &[]).1, APPROACHES, "B has what it needs");
    assert_eq!(room(&[case("A", &[], 1), case("B", &["A"], 2)], &[]).1, APPROACHES, "B works all the same");

    let at = |detail: &str| {
        let mut run = ran("c1", 1);
        run.run.detail = detail.into();
        run
    };
    let alone = [case("A", &[], 0)];
    assert_eq!(room(&alone, &[at("no page"), at("no button"), at("no button")]).0, TRIES + 1);
    let words = ["no", "page", "button", "code", "mail", "answer", "server", "price", "place", "name"];
    assert_eq!(room(&alone, &words.map(at)).0, TRIES + MORE_TRIES, "not for ever");
}
