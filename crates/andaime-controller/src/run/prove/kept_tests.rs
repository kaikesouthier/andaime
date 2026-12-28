//! What a batch is told of that worked on main, on a pretend worker, and what never holds it up.

use super::*;
use crate::git::MAIN;
use crate::run::prove::loop_tests::Loop;
use andaime_store::{BatchBinding, BatchTimings, NewTask, TaskData};
use serde_json::json;

/// All these share one worker, which takes one trial at a time.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The outcomes `ids`, which all worked in the last round on main.
async fn works(ids: &[&str]) -> Loop {
    let mut l = Loop::new(ids).await;
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty());
    l.bench.calls();
    l
}

impl Loop {
    async fn main(&self) -> String {
        self.kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap()
    }

    fn begin(&self, ctx: &RunCtx, batch: i64, base: &str, tasks: &[&str]) -> Trial {
        self.begin_as(ctx, batch, base, tasks, false)
    }

    fn begin_as(&self, ctx: &RunCtx, batch: i64, base: &str, tasks: &[&str], carried: bool) -> Trial {
        let row = GateBatchRow {
            id: batch,
            run_id: ctx.run_id,
            state: BatchState::Checking,
            base_sha: base.into(),
            head_sha: Some(format!("{batch:040}")),
            tree_sha: None,
            plan_fp: String::new(),
            worker_id: Some("w-1".into()),
            checkout_dir: String::new(),
            branch: String::new(),
            prev_branch: String::new(),
            branch_pending: false,
            step: 0,
            checks: Vec::new(),
            sample: None,
            main_test: None,
            timings: BatchTimings::default(),
            binding: BatchBinding::default(),
            reason: String::new(),
            created_at: 0,
            started_at: None,
            ready_at: None,
            ended_at: None,
            dir_clean: false,
        };
        let entry = |task: &&str| GateBatchEntryRow {
            batch_id: batch,
            gate_id: 0,
            attempt_id: 0,
            task_id: (*task).to_owned(),
            rank: 0,
            base_sha: String::new(),
            task_head_sha: String::new(),
            attempt_merged_sha: String::new(),
            attempt_tree_sha: String::new(),
            task_tests: None,
            audits: 0,
        };
        let entries: Vec<GateBatchEntryRow> = tasks.iter().map(entry).collect();
        let exec = Arc::clone(&self.bench) as Arc<dyn GateExec>;
        Trial::begin(ctx, &exec, &row, &entries, carried)
    }

    /// What the batch with this number, of `tasks` on `base`, is told, and what was asked for it.
    async fn tried(&self, batch: i64, base: &str, tasks: &[&str]) -> (Option<String>, Vec<String>) {
        self.bench.calls();
        let told = self.begin(&self.kit.ctx, batch, base, tasks).verdict().await;
        assert!(Book::of(&self.kit.ctx).await.unwrap().open.is_empty(), "it is over");
        (told, self.bench.calls())
    }

    fn green(&self, of: &[(&'static str, u32)]) {
        *self.bench.of.lock().unwrap() = of.to_vec();
    }

    async fn task(&self, title: &str, says: &str) -> TaskRow {
        let store = &self.kit.ctx.store;
        let task = NewTask {
            key: "k".into(),
            cluster: "core".into(),
            title: title.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { result: Some(json!({"summary": "Done", "done": says})), ..TaskData::default() },
        };
        let id = store.add_tasks(self.kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
        store.task(&id).await.unwrap().unwrap()
    }
}

fn count(calls: &[String], end: &str) -> usize {
    calls.iter().filter(|c| c.ends_with(end)).count()
}

/// Seen live: a page asked for one digit and a six instead of six digits. The test was said to be at fault, and a
/// test at fault holds nobody up: the change landed, and nobody could sign in any more.
#[tokio::test]
async fn a_batch_that_refuses_what_a_field_took_before_breaks_what_worked() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B"]).await;
    let main = l.main().await;
    *l.bench.says.lock().unwrap() = "refused The field 'Code' takes only what fits the pattern [0-9]6.";
    l.green(&[("A", 1)]);
    let (told, _) = l.tried(1, &main, &["T-1", "T-2"]).await;
    let told = told.unwrap();
    for part in ["2. [does not work] the account is made", "fits the pattern [0-9]6. The same test typed that before"] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
}

/// Seen live: a change to the rules of the sign-up form landed, for all checks of the project passed. Five
/// outcomes that had worked for a day began with signing up.
#[tokio::test]
async fn a_batch_that_breaks_what_worked_hears_what_a_customer_could_not_do() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B"]).await;
    let main = l.main().await;
    let (told, calls) = l.tried(1, &main, &["T-1", "T-2"]).await;
    assert_eq!(told, None);
    assert_eq!([".checkout", ".build", ".A.1", ".B.1"].map(|end| count(&calls, end)), [1; 4], "{calls:?}");
    assert!(calls.len() == 4 && calls.iter().all(|c| c.starts_with("batch.1.kept.")), "{calls:?}");

    l.green(&[("A", 1)]);
    let (told, calls) = l.tried(2, &main, &["T-1", "T-2"]).await;
    let told = told.unwrap();
    for part in [
        "A worked on main and does not work with T-1, T-2 merged into it",
        "1. [works] the page opens",
        "2. [does not work] the account is made",
        "    | it says 404",
        "    | listening",
    ] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    assert!(!told.contains("What to do"), "nobody knows yet who is at fault: {told}");
    let tries = [".A.1", ".A.2", ".alone.A.1"].map(|end| count(&calls, end));
    assert_eq!(tries, [2, 1, 1], "it is tried twice, and once more where nobody was before: {calls:?}");
    assert_eq!(count(&calls, ".main.checkout"), 0, "the last round tried this very main: {calls:?}");

    *l.bench.of.lock().unwrap() = vec![("A", 1), ("main.A", 3)];
    let (told, calls) = l.tried(3, &main, &["T-1"]).await;
    let told = told.unwrap();
    for part in [
        "with your branch merged",
        "- start `app`: ",
        "Merge main into your branch",
        "\"The test of A has to change: \"",
    ] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    assert_eq!((count(&calls, ".main.build"), count(&calls, ".main.A.1")), (1, 1), "before one goes back: {calls:?}");
}

#[tokio::test]
async fn an_outcome_that_main_lost_since_the_last_round_blames_nobody() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B"]).await;
    let main = l.git.land("src/rules.rs", "x\n").await;
    l.green(&[("A", 1)]);
    let (told, calls) = l.tried(1, &main, &["T-1"]).await;
    assert_eq!((told, count(&calls, ".main.build"), count(&calls, ".main.A.1")), (None, 1, 1), "{calls:?}");
    let (told, calls) = l.tried(2, &main, &["T-2"]).await;
    assert_eq!((told, count(&calls, ".B.1"), calls.len()), (None, 1, 3), "main said it already: {calls:?}");

    // On the next main it works again, and that is asked once too.
    let main = l.git.land("src/rules.rs", "y\n").await;
    l.green(&[("A", 1), ("main.A", 3)]);
    let (told, calls) = l.tried(3, &main, &["T-1", "T-2"]).await;
    assert!(told.is_some() && count(&calls, ".main.A.1") == 1, "{told:?} {calls:?}");
    let (told, calls) = l.tried(4, &main, &["T-3", "T-4"]).await;
    assert!(told.is_some() && !calls.iter().any(|c| c.contains(".main.")), "{told:?} {calls:?}");
}

/// Seen live: a recipe got one more stand-in, and until the next round no outcome worked with it as far as
/// anyone knew. Four changes landed untried in fourteen minutes, and six of seven outcomes were lost.
#[tokio::test]
async fn a_new_recipe_takes_no_protection_away_and_what_it_stops_blames_nobody() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B", "C"]).await;
    let main = l.main().await;
    l.new_recipe().await;
    assert_eq!(l.tried(1, &main, &["T-1", "T-2"]).await.0, None);

    l.green(&[("B", 1), ("main.B", 3)]);
    let (told, calls) = l.tried(2, &main, &["T-1", "T-2"]).await;
    assert!(told.unwrap().contains("B worked on main and does not work with T-1, T-2 merged into it"));
    assert_eq!(count(&calls, ".main.B.1"), 1, "the last round had another recipe, so main is asked: {calls:?}");

    // With that one nothing works any more, on main neither: one of them shows that.
    l.new_recipe().await;
    l.green(&[("A", 0), ("B", 0), ("C", 0)]);
    let (told, calls) = l.tried(3, &main, &["T-1"]).await;
    assert_eq!(told, None);
    let asked = ["A", "B", "C"].map(|id| count(&calls, &format!(".main.{id}.1")));
    assert_eq!(asked.iter().sum::<usize>(), 1, "{calls:?}");
    assert_eq!(calls.iter().filter(|c| c.contains(".kept.") && c.ends_with(".2")).count(), 1, "{calls:?}");
}

/// Seen live: a recipe was approved a second before a trial began with the old one. What the change broke failed
/// three times and worked on main, and then that counted for nothing: the change landed, and five outcomes
/// were lost.
#[tokio::test]
async fn a_recipe_that_changes_in_the_middle_of_a_trial_begins_it_again() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B"]).await;
    let main = l.main().await;
    *l.bench.fails.lock().unwrap() = &[".A.2", ".alone.A.1"];
    for (batch, with_the_new_one) in [(1, 1), (2, 3)] {
        l.green(&[("A", 1), ("main.A", 3)]);
        *l.bench.stuck.lock().unwrap() = ".A.2";
        let trial = l.begin(&l.kit.ctx, batch, &main, &["T-1"]);
        while count(&l.bench.calls(), ".A.2") == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        l.new_recipe().await;
        l.green(&[("A", with_the_new_one), ("main.A", 3)]);
        *l.bench.stuck.lock().unwrap() = "";
        l.bench.goes_on.notify_one();
        let told = trial.verdict().await;
        if with_the_new_one == 1 {
            assert!(told.unwrap().contains("A worked on main and does not work with your branch merged into it"));
        } else {
            assert_eq!(told, None);
        }
        let calls = l.bench.calls();
        let on_the_batch = |c: &&String| c.ends_with(".A.1") && !c.contains(".main.") && !c.contains(".alone.");
        assert_eq!(calls.iter().filter(on_the_batch).count(), 1, "it is asked with the new one: {calls:?}");
        assert!(Book::of(&l.kit.ctx).await.unwrap().open.is_empty());
    }
}

/// Seen live: after a round in which nothing started, a change landed that broke seven outcomes. None of them
/// was tried on it.
#[tokio::test]
async fn a_round_in_which_nothing_starts_takes_no_protection_away() {
    let _one = ONE.lock().await;
    let mut l = works(&["A", "B"]).await;
    *l.bench.unbuilt.lock().unwrap() = true;
    l.land("A").await;
    l.look().await;
    let last = l.kit.ctx.store.last_proof_runs("demo").await.unwrap();
    assert_eq!(last["B"].run.result, ProofResult::NotStarted);
    assert!(any(&l.kit.ctx).await);

    *l.bench.unbuilt.lock().unwrap() = false;
    l.green(&[("B", 1), ("main.B", 3)]);
    let main = l.main().await;
    let (told, calls) = l.tried(1, &main, &["T-1"]).await;
    assert!(told.unwrap().contains("B worked on main and does not work with your branch merged into it"));
    assert_eq!((count(&calls, ".A.1"), count(&calls, ".main.B.1")), (1, 1), "main itself is asked: {calls:?}");
}

#[tokio::test]
async fn neither_chance_nor_a_fault_of_the_machine_holds_a_batch_up() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B"]).await;
    let main = l.main().await;
    *l.bench.fails.lock().unwrap() = &[".A.1"];
    let (told, calls) = l.tried(1, &main, &["T-1"]).await;
    assert_eq!((told, count(&calls, ".A.2")), (None, 1), "it failed once");
    *l.bench.fails.lock().unwrap() = &[];

    l.green(&[("A", 1), ("main.A", 3)]);
    *l.bench.says_of.lock().unwrap() = vec![("A", "unfit nothing can be clicked")];
    assert_eq!(l.tried(2, &main, &["T-1"]).await.0, None, "the test failed by itself");
    l.bench.says_of.lock().unwrap().clear();

    for silent in [&[".build"][..], &[".A.1", ".B.1"], &[".A.2"]] {
        *l.bench.silent.lock().unwrap() = silent;
        assert_eq!(l.tried(3, &main, &["T-1"]).await.0, None, "{silent:?}");
    }
    *l.bench.silent.lock().unwrap() = &[];
    *l.bench.away.lock().unwrap() = true;
    assert_eq!(l.tried(4, &main, &["T-1"]).await.0, None, "the worker left");
    *l.bench.away.lock().unwrap() = false;
    l.green(&[]);
    *l.bench.ill.lock().unwrap() = "w-1";
    assert_eq!(l.tried(5, &main, &["T-1"]).await.0, None, "nothing works on this worker, and main neither");
    *l.bench.ill.lock().unwrap() = "";
    l.green(&[("A", 1), ("main.A", 3)]);
    assert!(l.tried(6, &main, &["T-1"]).await.0.is_some(), "all that was in the way is gone");
}

/// Seen live: a payment was booked too late now and then, and pages that had nothing to do with it went back for
/// "insufficient credit". Main had stopped there too, and worked again.
#[tokio::test]
async fn what_main_stumbles_over_too_is_tried_more_often_before_a_batch_is_at_fault() {
    let _one = ONE.lock().await;
    let mut l = works(&["A", "B"]).await;
    l.green(&[("A", 1)]);
    l.land("A").await;
    l.look().await;
    l.green(&[]);
    l.land("A").await;
    l.look().await;
    let main = l.main().await;

    *l.bench.fails.lock().unwrap() = &[];
    l.green(&[("A", 1), ("main.A", 3)]);
    let (told, calls) = l.tried(1, &main, &["T-1"]).await;
    assert!(told.is_some(), "it fails each time: {calls:?}");
    assert_eq!([".A.1", ".A.2", ".A.3", ".A.4"].map(|end| count(&calls, end)), [2, 1, 1, 1], "{calls:?}");

    // At another place main never stopped.
    l.green(&[("A", 0), ("main.A", 3)]);
    let (told, calls) = l.tried(2, &main, &["T-1"]).await;
    assert_eq!((told.is_some(), count(&calls, ".A.2"), count(&calls, ".A.3")), (true, 1, 0), "{calls:?}");
}

/// Seen live: the trial of one outcome changed a price, which stayed beside the program. The customer of the next
/// one had too little credit each time, and on main, where that one was tried alone, had enough.
#[tokio::test]
async fn what_fails_only_after_others_is_not_the_batch_s_fault_and_is_repaired() {
    let _one = ONE.lock().await;
    let mut l = works(&["A", "B", "C"]).await;
    let main = l.main().await;
    let ends = |calls: &[String]| [".A.1", ".alone.checkout", ".left"].map(|end| count(calls, end));
    l.green(&[("B", 1), ("main.B", 3), ("alone.B", 3)]);
    let (told, calls) = l.tried(1, &main, &["T-1"]).await;
    assert!(calls[2].ends_with(".A.1"), "this batch begins with A: {calls:?}");
    assert_eq!((told, ends(&calls)), (None, [1, 1, 1]), "{calls:?}");
    // The same once more, for the same order: as if it had not been tried yet.
    Book::change(&l.kit.ctx, |book| book.over.clear()).await.unwrap();
    l.green(&[("C", 1), ("main.C", 3)]);
    let (told, calls) = l.tried(1, &main, &["T-1"]).await;
    assert!(told.unwrap().contains("**C: "), "it fails alone too");
    assert_eq!(ends(&calls), [1, 1, 0], "{calls:?}");

    // Once is enough for a repair, and it says what stayed.
    l.green(&[]);
    super::super::ask_now(&l.kit.ctx).await.unwrap();
    l.look().await;
    let tasks = l.kit.ctx.store.tasks(l.kit.ctx.run_id).await.unwrap();
    let repair = tasks.iter().find(|t| t.title.starts_with("Repair what works only sometimes")).unwrap();
    let says = &repair.data.description;
    assert!(says.contains("worked in a new one") && says.contains("- `data/prices.json`"), "{says}");
}

#[tokio::test]
async fn a_product_that_cannot_be_built_any_more_is_broken_unless_main_cannot_be_either() {
    let _one = ONE.lock().await;
    let l = works(&["A"]).await;
    let main = l.main().await;
    *l.bench.unbuilt.lock().unwrap() = true;
    *l.bench.builds.lock().unwrap() = &[".main.build"];
    let told = l.tried(1, &main, &["T-1"]).await.0.unwrap();
    for part in ["cannot be built with your branch merged into main", "| sh: ./build.sh: not found", "- build: "] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    *l.bench.builds.lock().unwrap() = &[];
    for batch in [2, 3] {
        let (told, calls) = l.tried(batch, &main, &["T-1"]).await;
        assert_eq!((told, count(&calls, ".main.build")), (None, 1), "not on this worker, whatever the last round said");
    }
    let main = l.git.land("src/rules.rs", "x\n").await;
    for (batch, asked) in [(4, 1), (5, 0)] {
        let (told, calls) = l.tried(batch, &main, &["T-1"]).await;
        assert_eq!((told, count(&calls, ".main.build")), (None, asked), "no round tried this main: {calls:?}");
    }
}

#[tokio::test]
async fn an_outcome_holds_neither_the_work_on_it_nor_a_change_that_its_test_has_to_follow() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B"]).await;
    let main = l.main().await;
    l.green(&[("A", 1), ("main.A", 3)]);
    let asked = async |batch: i64, tasks: &[&str]| {
        let (told, calls) = l.tried(batch, &main, tasks).await;
        (told.is_some(), calls.iter().any(|c| c.contains(".A.")), count(&calls, ".B.1"))
    };
    let own = l.add("A").await;
    assert_eq!(asked(1, &[&own, "T-9"]).await, (false, false, 1));
    let other = l.task("Longer passwords", "Twelve characters now.").await;
    assert!(asked(2, &[&other.id]).await.0);
    let says =
        l.task("Longer passwords", "Twelve now. The test of `A` has to change: it types eight characters.").await;
    assert_eq!(asked(3, &[&says.id]).await, (false, false, 1));

    // Its auditor judges that beside the change, and a task that says nothing of the kind reads as before.
    let told = tell_auditor(&l.kit.ctx, &says).await.unwrap().unwrap();
    for part in ["**A: A works**", "2. the account is made", "    | it types eight characters.", "Judge this too"] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }
    assert_eq!(tell_auditor(&l.kit.ctx, &other).await.unwrap(), None);
}

#[tokio::test]
async fn where_nothing_works_yet_nothing_is_done() {
    let _one = ONE.lock().await;
    let l = Loop::new(&["A"]).await;
    let main = l.main().await;
    assert!(!any(&l.kit.ctx).await);
    assert_eq!(l.tried(1, &main, &["T-1"]).await, (None, Vec::new()));
}

#[tokio::test]
async fn what_a_batch_broke_is_tried_first_in_those_after_it() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B", "C", "D", "E", "F"]).await;
    let main = l.main().await;
    let first =
        |calls: &[String]| calls.iter().find(|c| c.ends_with(".1")).unwrap().rsplit('.').nth(1).unwrap().to_owned();
    let mut firsts = BTreeSet::new();
    for batch in 1..=8 {
        firsts.insert(first(&l.tried(batch, &main, &["T-1", "T-2"]).await.1));
    }
    assert!(firsts.len() > 1, "each batch begins with another: {firsts:?}");
    l.green(&[("C", 1)]);
    assert!(l.tried(20, &main, &["T-1", "T-2"]).await.0.is_some());
    l.green(&[]);
    for batch in 21..=25 {
        let (told, calls) = l.tried(batch, &main, &["T-1"]).await;
        assert_eq!((told, first(&calls).as_str(), calls.len()), (None, "C", 8), "{calls:?}");
    }
}

/// The controller stops in the middle of a trial. The one after it asks for the same calls, and the worker's
/// journal knows the answers. A batch that is over by then leaves nothing behind.
#[tokio::test]
async fn a_trial_goes_on_after_a_restart() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B"]).await;
    let main = l.main().await;
    let fresh = || RunCtx { shutdown: CancellationToken::new(), ..l.kit.ctx.clone() };
    let until = async |end: &str| {
        let mut calls = Vec::new();
        while count(&calls, end) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
            calls.extend(l.bench.calls());
        }
        calls
    };
    *l.bench.stuck.lock().unwrap() = ".B.1";
    let before = fresh();
    let trial = l.begin(&before, 1, &main, &["T-1"]);
    let calls = until(".B.1").await;
    before.shutdown.cancel();
    assert_eq!(trial.verdict().await, None);

    *l.bench.stuck.lock().unwrap() = "";
    let after = fresh();
    assert_eq!(l.begin(&after, 1, &main, &["T-1"]).verdict().await, None);
    let again = l.bench.calls();
    assert!(calls.iter().all(|c| again.contains(c)), "{calls:?} {again:?}");
    // Its batch may still be in its checks when the controller restarts once more.
    assert_eq!(l.begin(&fresh(), 1, &main, &["T-1"]).verdict().await, None);
    assert_eq!(l.bench.calls(), [""; 0], "what was tried is not tried again");

    *l.bench.stuck.lock().unwrap() = ".B.1";
    let before = fresh();
    let trial = l.begin(&before, 2, &main, &["T-1"]);
    until(".B.1").await;
    before.shutdown.cancel();
    trial.verdict().await;
    *l.bench.stuck.lock().unwrap() = "";
    assert_eq!(Book::of(&after).await.unwrap().open.len(), 1);
    assert_eq!(l.tried(3, &main, &["T-1"]).await.0, None);
}

/// One call hangs. The batch lands when its time is over, and the trial does not run on without it.
#[tokio::test]
async fn a_batch_waits_a_few_minutes_after_its_checks_and_longer_only_where_something_failed() {
    let _one = ONE.lock().await;
    let l = works(&["A"]).await;
    let main = l.main().await;
    for (batch, green, stuck, waits) in [(1, 3, ".A.1", LEAST), (2, 1, ".A.2", TOTAL)] {
        l.green(&[("A", green)]);
        *l.bench.stuck.lock().unwrap() = stuck;
        let trial = l.begin(&l.kit.ctx, batch, &main, &["T-1"]);
        while count(&l.bench.calls(), stuck) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        tokio::time::pause();
        let from = Instant::now();
        assert_eq!(trial.verdict().await, None);
        let waited = from.elapsed();
        tokio::time::resume();
        assert!(waited.abs_diff(waits) < Duration::from_secs(60), "{waited:?} of {waits:?}");
        while !Book::of(&l.kit.ctx).await.unwrap().open.is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// All of it was tried on another main. Now the two quickest are, for a minute together, and what fails there counts.
#[tokio::test]
async fn what_is_carried_is_tried_in_short() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B", "C"]).await;
    let (main, store) = (l.main().await, &l.kit.ctx.store);
    for (id, ms) in [("A", 50_000), ("B", 40_000), ("C", 45_000)] {
        let last = store.last_telling_run("demo", id).await.unwrap().unwrap().run;
        store.add_proof_run(NewProofRun { ms, ..last }).await.unwrap();
    }
    let carried = async |batch| {
        l.bench.calls();
        let told = l.begin_as(&l.kit.ctx, batch, &main, &["T-1", "T-2"], true).verdict().await;
        let calls = l.bench.calls();
        (told.is_some(), ["A", "B", "C"].map(|id| count(&calls, &format!(".{id}.1")).min(1)))
    };
    let _long = [Room::on(0, "w-1", false).unwrap(), Room::on(0, "w-1", false).unwrap()];
    assert_eq!(carried(1).await, (false, [0, 1, 1]), "beside a long trial on the same worker");
    l.green(&[("C", 1), ("main.C", 3)]);
    assert_eq!(carried(2).await, (true, [0, 1, 1]));
}

/// Other trials have the only worker: a batch waits for them, but not for ever. One that has too much to do it
/// takes after a minute.
#[tokio::test]
async fn a_batch_waits_a_few_minutes_for_room() {
    let _one = ONE.lock().await;
    let l = works(&["A"]).await;
    let main = l.main().await;
    let begins = async |batch| {
        let trial = l.begin(&l.kit.ctx, batch, &main, &["T-1"]);
        while !trial.progress.no_room.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        trial
    };
    let taken = [Room::on(0, "w-1", false).unwrap(), Room::on(0, "w-1", false).unwrap()];
    let trial = begins(1).await;
    tokio::time::pause();
    let from = Instant::now();
    assert_eq!(trial.verdict().await, None);
    assert!(from.elapsed().abs_diff(LEAST * 2) < Duration::from_secs(60), "{:?}", from.elapsed());
    tokio::time::resume();
    drop(taken);
    assert!(l.bench.calls().is_empty());

    l.green(&[("A", 1), ("main.A", 3)]);
    for (batch, strained) in [(2, false), (3, true)] {
        *l.bench.strained.lock().unwrap() = true;
        let trial = begins(batch).await;
        assert!(l.bench.calls().is_empty());
        *l.bench.strained.lock().unwrap() = strained;
        if strained {
            tokio::time::pause();
            tokio::time::advance(PICKY).await;
            tokio::time::resume();
        }
        assert!(trial.verdict().await.is_some(), "it is tried as soon as there is room");
        l.bench.calls();
    }
}

#[tokio::test]
async fn few_trials_run_at_once_and_two_on_a_worker() {
    let _one = ONE.lock().await;
    let first = Room::on(1, "room-1", false).unwrap();
    let second = Room::on(1, "room-1", false).unwrap();
    assert!(Room::on(1, "room-1", false).is_none());
    let others: Vec<Room> = (3..=AT_ONCE).filter_map(|n| Room::on(1, &format!("room-{n}"), false)).collect();
    assert!(others.len() == AT_ONCE - 2 && Room::on(1, "one-more", false).is_none() && !has_room());
    // What is carried has places of its own.
    let short: Vec<Room> = (1..=9).filter_map(|n| Room::on(1, &format!("room-{n}"), true)).collect();
    assert!(short.len() == SHORT_AT_ONCE && Room::on(1, "room-1", true).is_none());
    drop(first);
    assert!(has_room() && Room::on(1, "one-more", false).is_some() && Room::on(1, "one-more", true).is_none());
    assert!(Room::on(1, "room-1", false).is_some() && Room::on(1, "room-3", false).is_some());
    drop(second);
}

#[tokio::test]
async fn whose_checks_are_over_goes_first_and_then_who_has_the_fewest_trials() {
    let _one = ONE.lock().await;
    let mut taken: Vec<Room> = (0..AT_ONCE).filter_map(|n| Room::on(1, &format!("line-{n}"), false)).collect();
    let waits = |run| {
        let progress = Arc::<Progress>::default();
        (InLine::new(run, false, &progress), progress)
    };
    let free = || vec![(false, "line-a".to_owned()), (false, "line-b".to_owned())];
    let (many, few, awaited, nowhere) = (waits(1), waits(2), waits(1), waits(3));
    for one in [&awaited, &nowhere] {
        one.1.awaited.store(true, Ordering::Relaxed);
    }
    let all = || [&many, &few, &awaited].map(|one| one.0.take(free()));
    assert!(all().iter().all(Option::is_none), "there is no room");
    assert!(nowhere.0.take(Vec::new()).is_none(), "and who can go nowhere keeps nobody from it");

    let mut on = Vec::new();
    for turn in [2, 1, 0] {
        drop(taken.remove(0));
        let mut got = all();
        let (worker, room) = got[turn].take().expect("its turn");
        assert!(got.iter().all(Option::is_none), "only one at a time");
        on.push(worker);
        taken.push(room);
        match turn {
            2 => places().line.retain(|w| w.id != awaited.0.0),
            1 => places().line.retain(|w| w.id != few.0.0),
            _ => {}
        }
    }
    assert_eq!(on, ["line-a", "line-b", "line-a"], "where the fewest trials are");
}

#[tokio::test]
async fn what_has_to_change_is_said_in_one_sentence_for_each_outcome() {
    let l = Loop::new(&["A"]).await;
    let says = async |says: &str| claims(&l.task("t", says).await);
    let of = |id: &str, why: &str| (id.to_owned(), why.to_owned());
    assert_eq!(
        says("All done. The test of A4 has to change: the form asks for twelve. The test of **A7** has to change: so too.")
            .await,
        [of("A4", "the form asks for twelve."), of("A7", "so too.")]
    );
    for nothing in
        ["", "The test of A4 has to change", "The test of the form has to change: x", "The test of A4 passes"]
    {
        assert!(says(nothing).await.is_empty(), "{nothing}");
    }
}
