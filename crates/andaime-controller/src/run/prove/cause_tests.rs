//! Somebody looks for the cause at the third failed try, and the next task is what they found.

use super::desk::{both_ends, has_word};
use super::*;
use crate::run::gate::settle::all_cleanup_queues;
use crate::run::prove::doubt::Doubt;
use crate::run::prove::loop_tests::{Loop, Piece, asked_for};
use crate::run::prove::outsider::tests::products;
use crate::run::prove::write::tell_writer;
use crate::run::testkit::{call_answer, text};
use crate::run::{ModelRole, RunSettings};
use andaime_store::OutcomeState;
use serde_json::{Value, json};

const CAUSE: &str = "The page sends the form to /signup, and the server only knows /api/signup, so it answers 404.";

fn found(mend: &str, cause: &str, run: u32) -> Value {
    json!({"mend": mend, "cause": cause, "where": "src/routes.rs:12", "next": "let the page send to /api/signup", "run": run})
}

impl Loop {
    /// The next answers call these tools, one each.
    fn does(&self, calls: &[(&str, Value)]) {
        for (name, args) in calls {
            self.kit.script.push(call_answer(&[("c", name, args.clone())]));
        }
    }

    /// The test of A has a file with a line that nobody else would write.
    async fn with_a_file(&self) {
        let files = [("a_test.py".to_owned(), "find_a_link('Sign up', on='/').click()\n".to_owned())];
        let proof =
            Proof { run: "python3 \"$PROOF/a_test.py\"".into(), files: files.into(), secs: 30, ..Proof::default() };
        let proof = serde_json::to_value(proof).unwrap();
        self.kit.ctx.store.put_proof("demo", Some("A"), proof, "owner").await.unwrap();
    }

    /// `n` pieces of work land and bring no new step. Returns the piece after them.
    async fn in_vain(&mut self, mut asked: Vec<Piece>, n: usize) -> Vec<Piece> {
        for _ in 0..n {
            assert_eq!(asked_for(&asked), ["A"]);
            self.merge(&asked.remove(0).task.id).await;
            asked = self.look().await;
        }
        asked
    }

    /// What was said to the last session after its last call but one.
    fn told_last(&self) -> String {
        let seen = self.kit.script.seen();
        text(seen.last().unwrap().messages.last().unwrap())
    }
}

#[tokio::test]
async fn at_the_third_try_somebody_finds_the_cause_and_the_next_builder_begins_with_it() {
    let mut l = Loop::new(&["A"]).await;
    l.with_a_file().await;
    l.second_opinion();
    let asked = l.look().await;
    let mut asked = l.in_vain(asked, 2).await;
    assert_eq!(l.kit.script.requests(), 2, "only a look at the test after the first two");
    assert!(asked[0].text.contains("Nobody has looked for the cause yet"));

    l.outsider_makes(products(&[]));
    l.does(&[
        (RUN, json!({"product": true, "script": "curl -si $SITE_URL/signup"})),
        (FOUND, found("product", CAUSE, 1)),
    ]);
    l.bench.calls();
    let third = asked.remove(0).task.id;
    let (main, branch) = (l.git.rev("main").unwrap(), format!("task/{third}"));
    l.git.commit_on(&main, &branch, "src/page.rs", "post('/signup')\n");
    let [_, _, landed] = l.git.merge(&branch, "main", "gate/landing").unwrap();
    l.git.move_main(&landed).await;
    l.kit.ctx.store.set_task_state(&third, andaime_store::TaskState::Merged, None).await.unwrap();
    let asked = l.look().await;
    assert_eq!((asked_for(&asked), l.kit.script.requests()), (vec!["A"], 5));
    let text = &asked[0].text;
    for part in [
        "### What the cause is",
        &format!("**Cause:** {CAUSE}"),
        "**Where:** src/routes.rs:12",
        "    | $ curl -si $SITE_URL/signup",
        "    | STEP 1 wrong it says 404",
        "See it for yourself first",
    ] {
        assert!(text.contains(part), "{part}\n---\n{text}");
    }
    for part in ["Nobody has looked for the cause yet", "Take another way", "a_test.py"] {
        assert!(!text.contains(part), "{part}\n---\n{text}");
    }
    assert_eq!((l.row("A").await.approach, l.writers().await.len()), (2, 0));
    let told = l.kit.ctx.store.recent_events(20).await.unwrap();
    assert!(told.iter().any(|e| e.title.starts_with("A: somebody found out why step 1 fails")), "{told:?}");

    let first = crate::run::testkit::text(l.kit.script.seen()[3].messages.first().unwrap());
    for part in [
        "# Why does step 1 fail?",
        "3 pieces of work on it are over",
        &format!("- {third} (merged)"),
        &format!("- {third}: `git show -m --first-parent {}` (src/page.rs)", short(&landed)),
        "find_a_link('Sign up', on='/')",
        "\"script\": \"python3 \\\"$PROOF/a_test.py\\\"\"",
        "- [ok] the right product: every step works",
    ] {
        assert!(first.contains(part), "{part}\n---\n{first}");
    }

    // Nothing is left of it on the worker, and a restart asks for nothing twice.
    let left = l.kit.ctx.store.meta(&format!("looks.{}", l.kit.ctx.run_id)).await.unwrap();
    assert_eq!(left.as_deref(), Some("[]"));
    l.restart();
    assert!(l.look().await.is_empty());
    assert_eq!(l.kit.script.requests(), 5);
}

#[tokio::test]
async fn a_test_that_is_the_cause_goes_to_a_writer_with_what_shows_it() {
    let mut l = Loop::new(&["A"]).await;
    l.with_a_file().await;
    l.second_opinion();
    let asked = l.look().await;
    let mut asked = l.in_vain(asked, 2).await;
    l.outsider_makes(products(&[]));
    let why = "`a_test.py` clicks on a link 'Sign up' on the front page. The words only say that the page opens.";
    l.does(&[(RUN, json!({"product": true, "script": "python3 $PROOF/a_test.py"})), (FOUND, found("test", why, 1))]);
    l.merge(&asked.remove(0).task.id).await;
    assert!(l.look().await.is_empty() && l.look().await.is_empty(), "nobody builds for it");
    let (id, _) = l.writer("A").await;
    let task = l.kit.ctx.store.task(&id).await.unwrap().unwrap();
    let told = tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    for part in [why, "What shows it:", "$ python3 $PROOF/a_test.py", "src/routes.rs:12"] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    assert_eq!(l.row("A").await.approach, 1, "the approach is not used up by a wrong test");
}

/// No builder can change how the product is built and started, and no test said anything yet.
#[tokio::test]
async fn a_product_that_never_starts_has_its_cause_looked_for_too() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    *l.bench.unbuilt.lock().unwrap() = true;
    let asked = l.look().await;
    let mut asked = l.in_vain(asked, 2).await;
    assert_eq!(l.kit.script.requests(), 0, "a test that never ran is not doubted");

    l.outsider_makes(products(&[]));
    let why = "The recipe builds with ./build.sh, and the README says `make`: there is no such file in the project.";
    l.does(&[
        (RUN, json!({"product": true, "script": "true"})),
        (RUN, json!({"script": "ls; cat README.md"})),
        (FOUND, found("recipe", why, 1)),
    ]);
    l.merge(&asked.remove(0).task.id).await;
    assert!(l.look().await.is_empty() && l.look().await.is_empty(), "nobody builds for it");
    let seen = l.kit.script.seen();
    let first = text(seen[1].messages.first().unwrap());
    assert!(
        first.contains("**It does not build** in your workspace") && first.contains("./build.sh: not found"),
        "{first}"
    );
    let refused = text(seen[2].messages.last().unwrap());
    assert!(refused.contains("the product does not build") && refused.contains("without `product`"), "{refused}");
    let doubt = Doubt::of(&l.kit.ctx, "A").await.unwrap();
    assert!(doubt.starts && doubt.wrong[0].contains(why), "{doubt:?}");
    assert_eq!(l.writers().await.len(), 1);
}

#[tokio::test]
async fn where_nobody_finds_the_cause_the_test_is_looked_at_as_ever() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let asked = l.look().await;
    let mut asked = l.in_vain(asked, 2).await;
    // No model for the outsider, and none for whoever looks for the cause.
    l.kit.models.over_budget(ModelRole::Audit, 2);
    l.doubts("it types a name");
    l.merge(&asked.remove(0).task.id).await;
    assert!(l.look().await.is_empty());
    assert_eq!(l.kit.script.requests(), 3);
    let doubt = Doubt::of(&l.kit.ctx, "A").await.unwrap();
    assert_eq!(doubt.wrong, ["it types a name (test/a.py)"]);
    let left = l.kit.ctx.store.meta(&format!("looks.{}", l.kit.ctx.run_id)).await.unwrap();
    assert_eq!(left.as_deref(), Some("[]"));
}

/// Nothing is given up in the moment in which somebody knows why it fails, but that is so only once.
#[tokio::test]
async fn a_known_cause_is_worth_one_more_approach_and_no_more() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let mut asked = l.look().await;
    l.outsider_makes(products(&[]));
    for approach in 2..=4 {
        // The first two looks after each new approach are at the test alone.
        asked = in_vain_until_the_third(&mut l, asked).await;
        l.does(&[(RUN, json!({"product": true, "script": "curl $SITE_URL"})), (FOUND, found("product", CAUSE, 1))]);
        l.merge(&asked.remove(0).task.id).await;
        asked = l.look().await;
        if approach < 4 {
            assert_eq!((asked.len(), l.row("A").await.approach), (1, approach));
            assert!(asked[0].text.contains(CAUSE), "{}", asked[0].text);
        }
    }
    assert!(asked.is_empty(), "then it rests");
    assert_eq!(l.row("A").await.state, OutcomeState::Stuck);
}

/// Two pieces of work in vain, each followed by a look that finds the test right.
async fn in_vain_until_the_third(l: &mut Loop, mut asked: Vec<Piece>) -> Vec<Piece> {
    for _ in 0..2 {
        // What stands in the script is for the third.
        l.kit.models.over_budget(ModelRole::Audit, 1);
        l.merge(&asked.remove(0).task.id).await;
        asked = l.look().await;
        l.kit.models.over_budget(ModelRole::Audit, 0);
    }
    asked
}

#[tokio::test]
async fn a_builder_hears_nothing_of_the_test_and_a_cause_needs_a_run_that_shows_it() {
    let mut l = Loop::new(&["A"]).await;
    l.with_a_file().await;
    l.second_opinion();
    let asked = l.look().await;
    let mut asked = l.in_vain(asked, 2).await;
    l.outsider_makes(products(&[]));
    let names_it = format!("{CAUSE} See a_test.py.");
    l.does(&[
        (RUN, json!({"product": true, "script": "python3 $PROOF/a_test.py"})),
        (FOUND, found("product", "It fails.", 1)),
        (FOUND, found("product", CAUSE, 7)),
        (FOUND, found("product", &names_it, 1)),
        (FOUND, found("product", &names_it, 1)),
    ]);
    l.merge(&asked.remove(0).task.id).await;
    let asked = l.look().await;
    let seen = l.kit.script.seen();
    let told = |n: usize| text(seen[seen.len() - n].messages.last().unwrap());
    assert!(told(3).contains("say in `cause` what happens and why"), "{}", told(3));
    assert!(told(2).contains("there is no run 7"), "{}", told(2));
    assert!(l.told_last().contains("it names `a_test.py`"), "{}", l.told_last());
    // Handed back twice, it counts, without what a builder must not read.
    let text = &asked[0].text;
    assert!(text.contains(CAUSE) && text.contains("See (the test)."), "{text}");
    assert!(!text.contains("a_test.py") && !text.contains("This showed it"), "{text}");
}

#[tokio::test]
async fn a_machine_that_fails_is_the_owners_business() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let asked = l.look().await;
    let mut asked = l.in_vain(asked, 2).await;
    l.outsider_makes(products(&[]));
    let why = "The worker has no route to the machine that the product makes: every address of it times out.";
    l.does(&[(RUN, json!({"script": "ping -c1 192.0.2.1"})), (FOUND, found("machine", why, 1))]);
    l.merge(&asked.remove(0).task.id).await;
    let asked = l.look().await;
    assert!(asked[0].text.contains("takes the machine for it") && asked[0].text.contains(why), "{}", asked[0].text);
    let told = l.kit.ctx.store.recent_events(20).await.unwrap();
    let news = told.iter().find(|e| e.title.contains("because of the machine it runs on")).unwrap();
    assert_eq!(news.level, andaime_store::Level::Warn);
}

/// The first outcome is built alone. While it needs no builder, the next one gets them.
#[tokio::test]
async fn others_are_worked_on_while_somebody_looks_for_a_cause() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let asked = l.look().await;
    let mut asked = l.in_vain(asked, 2).await;
    l.tested("B", 1, &[]).await;
    assert!(l.look().await.is_empty(), "A is worked on");
    l.outsider_makes(products(&[]));
    l.does(&[(RUN, json!({"product": true, "script": "true"})), (FOUND, found("product", CAUSE, 1))]);
    *l.bench.stuck.lock().unwrap() = ".look.pwd";
    l.merge(&asked.remove(0).task.id).await;
    let on = async |l: &Loop| {
        let open = l.kit.ctx.store.open_tasks(l.kit.ctx.run_id).await.unwrap();
        open.into_iter().filter_map(|t| t.data.outcome).collect::<Vec<_>>()
    };
    for _ in 0..200 {
        l.prover.look().await.unwrap();
        if !on(&l).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(on(&l).await, ["B"]);
    *l.bench.stuck.lock().unwrap() = "";
    l.bench.goes_on.notify_one();
    l.look().await;
    assert_eq!(on(&l).await, ["B", "A"], "and then A goes on");
}

#[tokio::test]
async fn nothing_of_it_happens_where_it_is_switched_off() {
    let mut l = Loop::new(&["A"]).await;
    let asked = l.look().await;
    l.in_vain(asked, 3).await;
    assert_eq!(l.kit.script.requests(), 3);
    assert!(!RunSettings::clone(&l.kit.ctx.settings).flow.second_opinion);
}

#[tokio::test]
async fn only_so_many_look_for_a_cause_at_once() {
    let seats = Semaphore::new(PLACES);
    let mut held = Vec::new();
    while let Some(one) = place(&seats, Duration::from_millis(20)).await {
        held.push(one);
    }
    assert_eq!(held.len(), 4);
    held.pop();
    assert!(place(&seats, Duration::from_millis(20)).await.is_some());
}

/// A controller that stops in the middle leaves its checkouts behind, and the next one clears them.
#[tokio::test]
async fn what_a_stopped_controller_left_on_a_worker_is_cleared() {
    let l = Loop::new(&["A"]).await;
    let ctx = &l.kit.ctx;
    places::take(ctx, "w-1", "demo/one").await.unwrap();
    places::take(ctx, "w-1", "demo/two").await.unwrap();
    places::give_back(ctx, "w-1", "demo/one").await.unwrap();
    places::clear(ctx).await.unwrap();
    let left = ctx.store.meta(&format!("looks.{}", ctx.run_id)).await.unwrap();
    assert_eq!(left.as_deref(), Some("[]"));
    let queued: usize = all_cleanup_queues(ctx).await.unwrap().iter().map(|(_, dirs)| dirs.len()).sum();
    assert_eq!(queued, 2);
}

#[test]
fn a_name_is_found_for_itself_and_not_as_the_end_of_another() {
    assert!(has_word("see a.py, line 3", "a.py") && has_word("python3 $PROOF/a.py", "a.py"));
    assert!(!has_word("src/data.py", "a.py") && !has_word("sub-a.py", "a.py"));
    assert_eq!(both_ends("short", 10), "short");
    let long = both_ends(&format!("{}{}", "a".repeat(50), "b".repeat(50)), 30);
    assert!(long.starts_with("aaaaaaaaaa\n[… 70 characters") && long.ends_with("bbbb"), "{long}");
}

/// Beside a real product, with its log and the data it kept.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_script_runs_beside_the_product_and_its_stand_ins() {
    use crate::run::prove::exam::tests::{Here, board};
    let (recipe, proof, _) = board();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("board.py"), include_str!("testdata/board.py")).unwrap();
    let desk = Desk {
        exec: Arc::new(Here(dir.path().to_owned())),
        worker: "w".into(),
        dir: "here".into(),
        ids: "x.look".into(),
        commit: "0".repeat(40),
        proof,
        recipe,
        secret: vec!["board_test.py".into()],
        unbuilt: None,
        seen: Mutex::default(),
        gone: CancellationToken::new(),
    };
    let never = CancellationToken::new();
    let script = "python3 - <<'X'\nimport os, urllib.request as u\nurl = os.environ['SITE_URL']\n\
                  print(u.urlopen(url + '/').read().decode())\n\
                  print(u.urlopen(url + '/notes', b'key=k1&note=hello').read().decode())\nX\ncat \"$RUN/notes.json\"";
    let r = desk.run(&json!({"product": true, "script": script}), ("r1", &never)).await;
    assert!(!r.is_error, "{}", r.content);
    for part in ["Run 1:", "Leave a <b>note</b>", "[\"hello\"]", "== log site", "POST /notes"] {
        assert!(r.content.contains(part), "{part}\n---\n{}", r.content);
    }
    let test = json!({"product": true, "secs": 60, "script": "python3 \"$PROOF/board_test.py\""});
    let r = desk.run(&test, ("r2", &never)).await;
    assert!(r.content.contains("Run 2:") && r.content.contains("STEP 3 wrong"), "{}", r.content);
    let r = desk.run(&json!({"script": "ls"}), ("r3", &never)).await;
    assert!(r.content.contains("board.py"), "{}", r.content);
}
