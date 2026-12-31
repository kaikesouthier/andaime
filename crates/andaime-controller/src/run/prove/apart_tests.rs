//! Outcomes tried beside the rounds.

use super::super::loop_tests::Loop;
use super::super::{Proof, kept, round, standing};
use super::*;
use crate::config::{Config, Env};
use crate::git::MAIN;
use crate::services::Services;
use andaime_store::ProofRunRow;
use std::collections::BTreeMap;

/// Gives the project a service with places for machines, `box`.
pub(in crate::run::prove) async fn with_boxes(ctx: &RunCtx) -> tempfile::TempDir {
    with_boxes_for(ctx, "").await
}

/// As [`with_boxes`], with `more` in its section.
async fn with_boxes_for(ctx: &RunCtx, more: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("box.header");
    std::fs::write(&key, "X-Key: secret\n").unwrap();
    let config = format!(
        "[controller]\ndata_dir = '{}'\n[services.box]\nurl = 'http://127.0.0.1:9'\nprojects = ['demo']\n\
         env = 'BOX_URL'\nheader_file = '{}'\nallow = ['GET /**']\n{more}[[services.box.places]]\nids = '1-9'\n",
        dir.path().display(),
        key.display()
    );
    let config: Config = toml::from_str(&config).unwrap();
    let services = Services::open(&config, &Env::default(), ctx.store.clone()).await.unwrap().unwrap();
    ctx.hub.set_services(services);
    dir
}

/// A project with the outcomes `A`, which a round tried, and `BOX`, whose test makes a machine at the service `box`.
async fn world() -> (Loop, Apart, tempfile::TempDir) {
    world_for("").await
}

/// As [`world`], with `more` in the section of its service.
async fn world_for(more: &str) -> (Loop, Apart, tempfile::TempDir) {
    let mut l = Loop::new(&["A", "BOX"]).await;
    let (ctx, dir) = (l.kit.ctx.clone(), with_boxes_for(&l.kit.ctx, more).await);
    let files = BTreeMap::from([("box.py".to_owned(), "robot.place('BOX_URL')\n".to_owned())]);
    let proof = Proof { run: "prove".into(), secs: 30, files, ..Proof::default() };
    ctx.store.put_proof("demo", Some("BOX"), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    let apart = Apart::new(ctx, Arc::clone(&l.bench) as Arc<dyn GateExec>).await.unwrap();
    l.look().await;
    (l, apart, dir)
}

/// Begins what is due and carries it through. Returns the outcomes.
async fn go(apart: &Apart, failed: &mut Failed) -> Vec<String> {
    let mut tried = Vec::new();
    for (case, round, recipe) in apart.due(failed).await.unwrap() {
        let done = apart.one(&case, &round, &recipe).await;
        apart.ended(&case.row.id, done, failed).await.unwrap();
        tried.push(case.row.id);
    }
    tried
}

async fn last(l: &Loop, id: &str) -> Option<ProofRunRow> {
    super::super::list(&l.kit.ctx).await.unwrap().into_iter().find(|(row, _)| row.id == id).unwrap().1
}

/// Where some workers do not reach the machines, their tests run on those that do.
#[tokio::test]
async fn what_makes_machines_is_tried_where_they_can_be_reached() {
    let machine =
        Proof { run: "prove".into(), env: [("AT".into(), "$REAL_BOX_URL".into())].into(), ..Proof::default() };
    let of =
        |l: &Loop, all: &[&Proof]| super::super::where_to_try(&l.kit.ctx, l.bench.as_ref(), all.iter().copied(), "w-9");
    let on = |l: &Loop, proof: &Proof| of(l, &[proof]);

    let (l, _, _dir) = world().await;
    assert_eq!(on(&l, &machine), "w-9", "all reach them");

    let (l, apart, _dir) = world_for("workers = ['w-8']\n").await;
    assert!(matches!(apart.due(&Failed::new()).await, Err(GateError::NoWorker)), "none that reaches them is there");
    assert_eq!(on(&l, &machine), "w-9");

    let (l, apart, _dir) = world_for("workers = ['w-1']\n").await;
    assert_eq!(on(&l, &machine), "w-1");
    assert_eq!(on(&l, &Proof::default()), "w-9", "it needs none");
    assert_eq!(of(&l, &[&Proof::default(), &machine]), "w-1", "one of them needs it");
    let begun = apart.due(&Failed::new()).await.unwrap();
    let begun: Vec<_> = begun.iter().map(|(case, round, _)| (&*case.row.id, &*round.worker)).collect();
    assert_eq!(begun, [("BOX", "w-1")]);
}

/// A test on a fresh machine takes minutes: in a round it would keep every other outcome waiting, and at the gate
/// each change.
#[tokio::test]
async fn what_needs_a_machine_is_tried_beside_the_rounds_and_holds_no_change_up() {
    let (mut l, apart, _dir) = world().await;
    *l.bench.green.lock().unwrap() = 3;
    l.new_test("A", 40).await;
    l.look().await;
    assert!(last(&l, "A").await.is_some() && last(&l, "BOX").await.is_none(), "a round leaves it alone");
    let calls = l.bench.calls();
    assert!(!calls.iter().any(|id| id.contains(".BOX.")), "{calls:?}");

    let mut failed = Failed::new();
    assert_eq!(go(&apart, &mut failed).await, ["BOX"]);
    let run = last(&l, "BOX").await.unwrap();
    assert_eq!((run.run.green, run.run.result), (3, ProofResult::Green));
    assert!(go(&apart, &mut failed).await.is_empty(), "main did not move");
    let (_, _, all) = kept::on_main_now(&l.kit.ctx).await.unwrap();
    assert_eq!(all, ["A"], "no batch waits for a machine");

    // Main moves: that alone is no reason within the hour, and work on it is.
    l.land("A").await;
    assert_eq!(go(&apart, &mut failed).await, ["A"]);
    l.land("BOX").await;
    assert_eq!(go(&apart, &mut failed).await, ["BOX"]);
    assert_eq!(l.kit.ctx.store.meta(&key(l.kit.ctx.run_id)).await.unwrap().as_deref(), Some("{}"));
}

/// The places can all be taken, and a machine may fail to start. Neither says anything about the product.
#[tokio::test]
async fn without_a_machine_nothing_is_said_about_the_product_and_it_is_tried_again_later() {
    let (l, apart, _dir) = world().await;
    l.bench.says_of.lock().unwrap().push(("BOX", "later no place was free"));
    let mut failed = Failed::new();
    assert_eq!(go(&apart, &mut failed).await, ["BOX"]);
    assert!(last(&l, "BOX").await.is_none(), "nothing is kept of it");
    assert_eq!(failed.get("BOX").unwrap().0, 1);
    assert!(go(&apart, &mut failed).await.is_empty(), "not at once");
    failed.insert("BOX".into(), (1, Instant::now()));
    l.bench.says_of.lock().unwrap().clear();
    assert_eq!(go(&apart, &mut failed).await, ["BOX"]);
    assert!(failed.is_empty() && last(&l, "BOX").await.is_some());
}

#[tokio::test]
async fn it_goes_on_after_a_restart_by_the_same_calls() {
    let (l, apart, _dir) = world().await;
    let (_, round, _) = apart.due(&Failed::new()).await.unwrap().remove(0);
    assert!(apart.due(&Failed::new()).await.unwrap().is_empty(), "it is under way");
    let again = Apart::new(l.kit.ctx.clone(), Arc::clone(&l.bench) as Arc<dyn GateExec>).await.unwrap();
    let (case, resumed, recipe) = again.due(&Failed::new()).await.unwrap().remove(0);
    assert_eq!((&resumed.ids, &resumed.dir, resumed.since), (&round.ids, &round.dir, round.since));
    again.one(&case, &resumed, &recipe).await.unwrap();
    let row = l.row("BOX").await;
    assert_ne!(standing(&row, last(&l, "BOX").await.as_ref()), super::super::Standing::Untested);
}

/// Seen live: an installer did all its steps on a new server and was called a pretender, for it did them as well
/// with the panel in the checkout switched off.
#[tokio::test]
async fn what_is_installed_on_a_machine_does_not_go_through_the_checkout() {
    let (l, apart, _dir) = world().await;
    let boxes = ["BOX_URL".to_owned()];
    let installs =
        Proof { through: vec!["app".into()], ..super::super::proof(&l.kit.ctx, "BOX").await.unwrap().unwrap().1 };
    assert!(installs.installs(&boxes));
    let given = Proof { env: [("BOX_URL".to_owned(), "$REAL_BOX_URL".to_owned())].into(), ..installs.clone() };
    assert!(given.makes_machines(&boxes) && !given.installs(&boxes), "there the product makes the machine");

    let store = &l.kit.ctx.store;
    store.put_proof("demo", Some("BOX"), serde_json::to_value(installs).unwrap(), "owner").await.unwrap();
    *l.bench.green.lock().unwrap() = 3;
    assert_eq!(go(&apart, &mut Failed::new()).await, ["BOX"]);
    let run = last(&l, "BOX").await.unwrap().run;
    assert_eq!((run.result, run.green), (ProofResult::Green, 3), "{}", run.detail);
}

/// Seen live: half the tests of a project named the variable, for the recipe put a stand-in there. All of them
/// waited for the hourly try, and no change that landed was measured by them.
#[test]
fn a_test_that_asks_the_stand_in_makes_no_machine() {
    let boxes = ["BOX_URL".to_owned()];
    let test = |text: &str| Proof { files: [("a.py".to_owned(), text.to_owned())].into(), ..Proof::default() };
    assert!(!test("ask('GET', os.environ['BOX_URL'] + '/list')").makes_machines(&boxes));
    assert!(test("robot.place(\"BOX_URL\")").makes_machines(&boxes));
    assert!(test("curl \"$BOX_URL/.place\"").makes_machines(&boxes));
    assert!(test("from robot import place\nbox = place('BOX_URL')").makes_machines(&boxes));
    assert!(!test("os.environ['BOX_URL'].replace('a', 'b')").makes_machines(&boxes));
    assert!(!test("robot.place('OTHER_URL')").makes_machines(&boxes));
    // The product itself makes the machine.
    let env = [("BOX_URL".to_owned(), "$REAL_BOX_URL".to_owned())].into();
    let real = Proof { run: "prove".into(), secs: 30, env, ..Proof::default() };
    assert!(real.makes_machines(&boxes));
    let known = Recipe { env: [("BOX_URL".to_owned(), "http://127.0.0.1:1".to_owned())].into(), ..Recipe::default() };
    assert_eq!(real.check(Some(&known)), Ok(()));
    assert!(real.check(Some(&Recipe::default())).unwrap_err().contains("`BOX_URL`"));
}

/// Seen live: a round took 11 to 30 minutes in every project, and work that landed meanwhile showed only in the next
/// one what it was good for. Nobody went on with its outcome until then.
#[tokio::test]
async fn what_somebody_waits_for_is_tried_at_once_and_the_round_leaves_it_out() {
    let mut l = Loop::new(&["A", "B", "C"]).await;
    l.look().await;
    let apart = Apart::new(l.kit.ctx.clone(), Arc::clone(&l.bench) as Arc<dyn GateExec>).await.unwrap();
    let mut failed = Failed::new();
    assert!(go(&apart, &mut failed).await.is_empty(), "nobody waits");

    // A round is at A when work lands on B and C gets another test.
    l.new_test("A", 40).await;
    *l.bench.stuck.lock().unwrap() = ".A.1";
    l.bench.calls();
    l.bench.of.lock().unwrap().push(("B", 2));
    let bench = Arc::clone(&l.bench);
    let beside = async {
        while !bench.calls().iter().any(|call| call.ends_with(".A.1")) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::select! {
        done = l.prover.look() => panic!("A is still being tried: {done:?}"),
        () = beside => {}
    }
    l.land("B").await;
    l.new_test("C", 40).await;
    let begun = apart.due(&failed).await.unwrap();
    let ids: Vec<&str> = begun.iter().map(|(case, ..)| case.row.id.as_str()).collect();
    assert_eq!(ids, ["B", "C"], "and A is being tried by the round");
    assert!(apart.due(&failed).await.unwrap().is_empty(), "they are under way");
    let (b, c) = (&begun[0], &begun[1]);
    let done = apart.one(&b.0, &b.1, &b.2).await;
    apart.ended("B", done, &mut failed).await.unwrap();
    assert_eq!(last(&l, "B").await.unwrap().run.green, 2);

    // The round goes on: B was tried since, and C is being tried.
    *l.bench.stuck.lock().unwrap() = "";
    l.bench.calls();
    l.look().await;
    let calls = l.bench.calls();
    let tried = |id: &str| calls.iter().any(|call| call.contains(&format!(".{id}.")));
    assert!(tried("A") && !tried("B") && !tried("C"), "{calls:?}");
    let done = apart.one(&c.0, &c.1, &c.2).await;
    apart.ended("C", done, &mut failed).await.unwrap();
    assert!(go(&apart, &mut failed).await.is_empty());
    assert_eq!(under_way(&l.kit.ctx).await.unwrap(), Memory::new());
}

/// Seen live: one worker tried 22 outcomes one after another for 48 minutes, and the others had little to do.
#[tokio::test]
async fn what_takes_long_is_tried_for_the_round_where_there_is_room() {
    let l = Loop::new(&["A", "B", "C", "D", "E"]).await;
    let ctx = &l.kit.ctx;
    let apart = Apart::new(ctx.clone(), Arc::clone(&l.bench) as Arc<dyn GateExec>).await.unwrap();
    // All were tried on main as it is. E took a second, and the others minutes.
    let commit = ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    let before = Round { commit, worker: "w-1".into(), recipe: 1, since: now_ms(), ..Round::default() };
    for case in apart.prover.cases().await.unwrap() {
        let green = Seen { green: 3, ..Seen::none(ProofResult::Green, String::new(), String::new()) };
        let ms = if case.row.id == "E" { 1_000 } else { 90_000 };
        apart.prover.found(&case, &before, ms, green).await.unwrap();
    }
    let failed = Failed::new();
    *l.bench.more.lock().unwrap() = &["w-2", "w-3", "w-4"];
    assert!(apart.due(&failed).await.unwrap().is_empty(), "no round goes on");

    let round = Round { since: before.since + 1, now: Some(("A".into(), 1)), ..before };
    let mut memory = round::memory(&ctx.store, ctx.run_id).await.unwrap();
    memory.round = Some(round);
    ctx.store.set_meta(&format!("prove.{}", ctx.run_id), &serde_json::to_string(&memory).unwrap()).await.unwrap();
    *l.bench.more.lock().unwrap() = &[];
    assert!(apart.due(&failed).await.unwrap().is_empty(), "the round has the only worker");
    *l.bench.more.lock().unwrap() = &["w-2", "w-3", "w-4"];
    let begun = apart.due(&failed).await.unwrap();
    let begun: Vec<_> = begun.iter().map(|(case, round, _)| (&*case.row.id, &*round.worker)).collect();
    assert_eq!(begun, [("B", "w-2"), ("C", "w-3")], "A is being tried, and D is left to the round");
    assert!(apart.due(&failed).await.unwrap().is_empty());

    // Somebody waits for E, and there is a place for that.
    l.new_test("E", 40).await;
    let begun = apart.due(&failed).await.unwrap();
    assert_eq!(begun.iter().map(|(case, ..)| case.row.id.as_str()).collect::<Vec<_>>(), ["E"]);
}

/// What an older main showed is not kept over what a newer one did.
#[tokio::test]
async fn an_answer_about_an_older_main_comes_too_late() {
    let l = Loop::new(&["A"]).await;
    let apart = Apart::new(l.kit.ctx.clone(), Arc::clone(&l.bench) as Arc<dyn GateExec>).await.unwrap();
    let (case, round, _) = apart.due(&Failed::new()).await.unwrap().remove(0);
    let newer = Round { since: round.since + 1, commit: "newer".into(), ..round.clone() };
    let seen = |green| Seen { green, ..Seen::none(ProofResult::Wrong, String::new(), String::new()) };
    apart.prover.found(&case, &newer, 1, seen(2)).await.unwrap();
    apart.prover.found(&case, &round, 1, seen(0)).await.unwrap();
    let last = last(&l, "A").await.unwrap();
    assert_eq!((last.run.commit.as_str(), last.run.green), ("newer", 2));
}
