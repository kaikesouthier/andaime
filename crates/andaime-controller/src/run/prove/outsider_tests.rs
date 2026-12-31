//! What an outsider makes from the words alone, and what a test's writer and its reader hear of it.

use super::*;
use crate::run::prove::loop_tests::{Loop, draft_of_b};
use crate::run::testkit::{call_answer, text};
use crate::run::{Caller, ModelRole, RunSettings};
use serde_json::{Value, json};

impl Loop {
    /// As a controller has it whose settings say nothing of it.
    pub(in crate::run::prove) fn second_opinion(&mut self) {
        let mut settings: RunSettings = (*self.kit.ctx.settings).clone();
        settings.flow.second_opinion = true;
        self.kit.ctx.settings = Arc::new(settings);
        self.restart();
    }

    /// The outsider's next answer.
    pub(in crate::run::prove) fn outsider_makes(&self, args: Value) {
        self.kit.script.push(call_answer(&[("p", PRODUCTS, args)]));
    }

    /// A writer who has a test for B in its folder that noticed all three wrong products of its own.
    async fn drafted(&mut self) -> Caller {
        self.bench.of.lock().unwrap().push(("A", 3));
        self.untested("B", 2, &["A"]).await;
        self.look().await;
        let (id, caller) = self.writer("B").await;
        self.redrafts(&id, "import robot\n");
        self.bench.notices.lock().unwrap().extend([("no-page", 0), ("lost", 1), ("twice", 2)]);
        caller
    }

    /// The writer's test is `test` now.
    fn redrafts(&self, id: &str, test: &str) {
        let mut files = draft_of_b();
        files.iter_mut().find(|(name, _)| name.ends_with("/b.py")).unwrap().1 = test.to_owned();
        let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
        let main = self.git.rev("main").unwrap();
        *self.bench.head.lock().unwrap() = self.git.commit_all_on(&main, &format!("task/{id}"), &files);
    }

    /// How often the test was run on an outsider's products.
    fn runs(&self) -> usize {
        self.bench.calls().iter().filter(|c| c.contains(".made.") && c.contains(".B.")).count()
    }
}

/// Products as an outsider hands them in, with these wrong ones.
pub(in crate::run::prove) fn products(wrong: &[(&str, u32)]) -> Value {
    let wrong: Vec<Value> =
        wrong.iter().map(|(name, step)| json!({"name": name, "step": step, "says": format!("it is {name}")})).collect();
    json!({
        "files": {"made/product.py": "serve_otherwise()\n"},
        "start": "exec python3 \"$PROOF/made/product.py\"",
        "ready": "true",
        "wrong": wrong,
    })
}

#[tokio::test]
async fn a_test_is_tried_on_products_of_somebody_who_never_saw_it() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let caller = l.drafted().await;
    l.bench.notices.lock().unwrap().push(("says-done", 1));
    l.outsider_makes(products(&[("says-done", 2)]));
    l.auditor_says(json!({"decision": "approve"}));
    l.bench.calls();
    let r = l.finish(&caller, "c1", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert_eq!(l.runs(), 2, "one run for each product");

    let asked = l.kit.script.next_request().await;
    for part in ["B works", "Names: Button Pay", "PAY_URL", "serve()\n", "- `app`, which is ready once"] {
        assert!(asked.contains(part), "{part}\n---\n{asked}");
    }
    for hidden in ["b.py", "import robot", "small.py", "no-page", "outcome-test"] {
        assert!(!asked.contains(hidden), "an outsider must not know `{hidden}`:\n{asked}");
    }
    let read = l.kit.script.next_request().await;
    for part in [
        "- [ok] the right product: every step works",
        "- [ok] wrong at step 2: `says-done`, it is says-done: step 2 says wrong",
        "So the test takes and refuses them as it must.",
    ] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }
    assert!(!read.contains("Answer this first"), "nothing is disputed: {read}");
    assert_eq!(l.kit.script.requests(), 2);
    assert!(crate::run::prove::proof(&l.kit.ctx, "B").await.unwrap().is_some());
}

/// The auditor says once whether the words allow it, and the next version of the test is tried on the same
/// products.
#[tokio::test]
async fn a_right_product_that_a_test_refuses_is_judged_by_whoever_reads_the_test() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let caller = l.drafted().await;
    *l.bench.refuses_outsider.lock().unwrap() = true;
    l.outsider_makes(products(&[("says-done", 2)]));
    l.outsider_makes(json!({"stands": "Step 1 says that the page opens, and it opens after a redirect."}));
    l.auditor_says(json!({"decision": "send_back", "reasons": ["`b.py` takes no redirect, and the words allow one"]}));
    let r = l.finish(&caller, "c1", json!({})).await;
    assert!(r.is_error && !r.end, "{}", r.content);
    for part in ["- `b.py` takes no redirect", "- [NOT TAKEN] the right product: step 1 says wrong"] {
        assert!(r.content.contains(part), "{part}\n---\n{}", r.content);
    }
    let seen = l.kit.script.seen();
    let told = text(seen[1].messages.last().unwrap());
    assert!(told.contains("The robot does not take your right product: step 1 was carried out"), "{told}");
    assert!(
        told.contains("it says 404") && !told.contains("says-done"),
        "the wrong ones wait for the right one: {told}"
    );
    let read = text(seen[2].messages.first().unwrap());
    for part in ["do they allow this product?", "    | Step 1 says that the page opens", "send the test back"] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }

    // The writer mends the test. Nobody makes new products for it.
    l.bench.calls();
    *l.bench.refuses_outsider.lock().unwrap() = false;
    l.bench.notices.lock().unwrap().push(("says-done", 1));
    l.redrafts(caller.task.as_deref().unwrap(), "import robot, redirects\n");
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&caller, "c2", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert_eq!((l.kit.script.requests(), l.runs()), (4, 2));
    let read = text(l.kit.script.seen()[3].messages.first().unwrap());
    assert!(read.contains("- [ok] the right product: every step works"), "{read}");
}

#[tokio::test]
async fn a_wrong_product_that_a_test_takes_is_mended_or_stood_by() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let caller = l.drafted().await;
    l.outsider_makes(products(&[("says-done", 2)]));
    l.outsider_makes(products(&[("nothing-kept", 3)]));
    l.outsider_makes(json!({"stands": "Step 3 says that they are signed in, and they are not."}));
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&caller, "c1", json!({})).await;
    assert!(r.end && !r.is_error, "the auditor decides, not the outsider: {}", r.content);
    let seen = l.kit.script.seen();
    let told = text(seen[1].messages.last().unwrap());
    assert!(told.contains("The robot takes your right product, and also: `says-done`"), "{told}");
    let read = text(seen[3].messages.first().unwrap());
    for part in ["- The test takes for right: `nothing-kept`.", "- [NOT NOTICED] wrong at step 3: `nothing-kept`"] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }
    assert!(!read.contains("says-done"), "what was mended is no question any more: {read}");
    let kept = Kept::of(&l.kit.ctx, "B").await.unwrap();
    assert!(!kept.made.start.is_empty() && kept.made.faults.is_empty(), "it was answered once: {kept:?}");
}

/// Its maker found no reason why it is right: then it says nothing about the test.
#[tokio::test]
async fn a_product_that_nobody_stands_by_and_an_outsider_who_cannot_come_hold_nothing_up() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let caller = l.drafted().await;
    *l.bench.refuses_outsider.lock().unwrap() = true;
    for _ in 0..HAND_INS {
        l.outsider_makes(products(&[]));
    }
    l.auditor_says(json!({"decision": "send_back", "reasons": ["say more in step 2"]}));
    let r = l.finish(&caller, "c1", json!({})).await;
    assert!(r.content.contains("- say more in step 2") && !r.content.contains("somebody made"), "{}", r.content);
    let read = text(l.kit.script.seen().last().unwrap().messages.first().unwrap());
    assert!(!read.contains("somebody who never saw it"), "{read}");

    // No model is left for it, and the auditor reads the test all the same.
    let before = l.kit.script.requests();
    l.kit.models.over_budget(ModelRole::Audit, 1);
    l.redrafts(caller.task.as_deref().unwrap(), "import robot, more\n");
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&caller, "c2", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert_eq!(l.kit.script.requests(), before + 1);
}

#[tokio::test]
async fn a_hand_in_that_cannot_be_tried_is_refused_with_the_reason() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let caller = l.drafted().await;
    let changed = |name: &str, value: Value| {
        let mut all = products(&[]);
        all[name] = value;
        all
    };
    let fault = |name: &str, step: u32| json!([{"name": name, "step": step, "says": "it is wrong"}]);
    let cases = [
        (changed("files", json!({"robot.py": "x"})), "`robot.py` must begin with `made/`"),
        (changed("start", json!("python3 \"$PROOF/made/other.py\"")), "`$PROOF/made/other.py`, which is not among"),
        (changed("ready", json!(" ")), "`start` and `ready` are both needed"),
        (changed("wrong", fault("Not Plain", 1)), "`Not Plain` is no name"),
        (changed("wrong", fault("late", 4)), "`late`: there are the steps 1 to 3"),
        (changed("port", json!(1)), "is not what `products` takes"),
        (json!({"stands": "it is right"}), "nothing was tried yet"),
    ];
    for (args, _) in &cases {
        l.outsider_makes(args.clone());
    }
    l.outsider_makes(products(&[]));
    l.auditor_says(json!({"decision": "approve"}));
    l.bench.calls();
    let r = l.finish(&caller, "c1", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    let seen = l.kit.script.seen();
    for (n, (_, why)) in cases.iter().enumerate() {
        let told = text(seen[n + 1].messages.last().unwrap());
        assert!(told.contains(why), "{why}\n---\n{told}");
    }
    assert_eq!(l.runs(), 1, "only what can be tried is tried");
}

/// A slow test leaves no time for all of them, and what was seen until then counts.
#[tokio::test]
async fn what_was_tried_before_the_time_was_over_counts() {
    let l = Loop::new(&["A"]).await;
    *l.bench.stuck.lock().unwrap() = ".A.2";
    let bench = Bench {
        exec: Arc::clone(&l.bench) as Arc<dyn GateExec>,
        worker: "w-1".into(),
        dir: "d".into(),
        ids: "x.made.1".into(),
        outcome: "A".into(),
        steps: 3,
        proof: Proof { run: "prove".into(), secs: 30, ..Proof::default() },
        recipe: Recipe { start_secs: 5, ..Recipe::default() },
        ready: [("made/ready.py".to_owned(), "# ready".to_owned())].into(),
        until: Instant::now() + Duration::from_millis(400),
        turn: AtomicU32::new(0),
        gone: CancellationToken::new(),
    };
    let desk = Desk { bench, handed: Mutex::default() };
    let never = CancellationToken::new();
    let said = desk.products(&products(&[("says-done", 2), ("lost", 3)]), &never).await;
    assert!(said.end && !said.is_error, "{}", said.content);
    let taken = desk.taken().unwrap();
    assert_eq!(taken.made.files["made/ready.py"], "# ready", "what lies ready goes with its own files");
    let found = taken.found;
    assert!(!found.fails && found.passed.is_empty(), "{}", found.report);
    assert_eq!(found.report.matches("- [says nothing] ").count(), 2, "{}", found.report);
    let said = desk.products(&products(&[]), &never).await;
    assert!(said.end && said.content.contains("no time left"), "{}", said.content);
}

/// Other words, or stand-ins that answer otherwise, make other products.
#[tokio::test]
async fn products_are_made_anew_when_the_words_change_and_kept_when_the_test_does() {
    let mut l = Loop::new(&["A"]).await;
    l.second_opinion();
    let ctx = l.kit.ctx.clone();
    let commit = l.git.rev("main").unwrap();
    let recipe = Recipe {
        start: vec![super::super::Service { name: "app".into(), start: "run".into(), ready: "true".into() }],
        start_secs: 5,
        ..Recipe::default()
    };
    let proof = |run: &str| Proof { run: run.into(), secs: 30, ..Proof::default() };
    let mut row = l.row("A").await;
    let try_it = async |row: &OutcomeRow, proof: &Proof, recipe: &Recipe| {
        let ids = format!("x.made.{}", repo::new_ulid());
        let asked = Asked {
            ctx: &ctx,
            exec: Arc::clone(&l.bench) as Arc<dyn GateExec>,
            worker: "w-1",
            dir: "d",
            ids,
            commit: &commit,
            row,
            proof,
            recipe,
            goal: "",
            asker: None,
        };
        shown(asked, &CancellationToken::new()).await
    };
    l.bench.notices.lock().unwrap().push(("says-done", 1));
    let requests = || l.kit.script.requests();
    l.outsider_makes(products(&[("says-done", 2)]));
    let first = try_it(&row, &proof("one"), &recipe).await.unwrap();
    assert!(!first.is_disputed() && first.files().contains_key("given/another-product/made/product.py"));
    l.bench.calls();
    assert!(try_it(&row, &proof("one"), &recipe).await.is_some());
    assert!(l.bench.calls().is_empty(), "the same test says the same");
    assert!(try_it(&row, &proof("two"), &recipe).await.is_some());
    assert_eq!((requests(), l.bench.calls().iter().filter(|c| c.contains(".A.")).count()), (1, 2));

    row.data.steps[0].names = vec!["Page /start".into()];
    l.outsider_makes(products(&[]));
    assert!(try_it(&row, &proof("two"), &recipe).await.is_some());
    assert_eq!(requests(), 2, "a new name, a new product");

    // It fails beside other stand-ins: it was made for those it knew.
    *l.bench.refuses_outsider.lock().unwrap() = true;
    let other = Recipe { files: [("pay.py".to_owned(), "answers_otherwise()".to_owned())].into(), ..recipe.clone() };
    l.outsider_makes(products(&[]));
    l.outsider_makes(json!({"stands": "the page opens"}));
    assert!(try_it(&row, &proof("two"), &other).await.unwrap().is_disputed());
    assert_eq!(requests(), 4);
}

/// The whole of it on real programs: a board that is built otherwise, and one that keeps nothing.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_real_test_takes_a_board_that_is_made_otherwise_and_refuses_one_that_forgets() {
    use crate::run::prove::exam::tests::{Here, board, row};
    let (recipe, proof, _) = board();
    let dir = tempfile::tempdir().unwrap();
    let row = row();
    let bench = |proof: Proof| Bench {
        exec: Arc::new(Here(dir.path().to_owned())),
        worker: "w".into(),
        dir: "here".into(),
        ids: "x.made.1".into(),
        outcome: row.id.clone(),
        steps: row.steps(),
        proof,
        recipe: recipe.clone(),
        ready: ready::files(&row, FOLDER),
        until: Instant::now() + BUDGET,
        turn: AtomicU32::new(0),
        gone: CancellationToken::new(),
    };
    // Its pages say other things, and it answers a form with another redirect.
    let other = include_str!("testdata/board.py")
        .replace("The board.", "Welcome to the wall")
        .replace("send_response(303)", "send_response(302)")
        .replace("<title>Board</title>", "<title>The wall</title>");
    let wrong = [("forgets", 3), ("tells-twice", 4)];
    let made = json!({
        "files": {"made/wall.py": other},
        "start": "exec python3 \"$PROOF/made/wall.py\"",
        "ready": "python3 -c \"import urllib.request as u; u.urlopen('$SITE_URL/')\"",
        "wrong": wrong.map(|(name, step)| json!({"name": name, "step": step, "says": format!("it {name}")})),
    });
    let never = CancellationToken::new();
    let desk = Desk { bench: bench(proof.clone()), handed: Mutex::default() };
    let said = desk.products(&made, &never).await;
    assert!(said.end && !said.is_error, "{}", said.content);
    let found = desk.taken().unwrap().found;
    assert_eq!((found.fails, found.passed.len()), (false, 0), "{}", found.report);
    assert_eq!(found.report.lines().count(), 3, "{}", found.report);

    // A test that never asks the post office takes the one that tells it twice.
    let mut lax = proof;
    let text = include_str!("testdata/board_test.py").replace("if letters.count({\"text\": text}) != 1:", "if False:");
    lax.files.insert("board_test.py".into(), text);
    let desk = Desk { bench: bench(lax), handed: Mutex::default() };
    let said = desk.products(&made, &never).await;
    assert!(!said.end && said.content.contains("and also: `tells-twice`"), "{}", said.content);
    assert_eq!(desk.taken().unwrap().found.passed, ["tells-twice"]);
}
