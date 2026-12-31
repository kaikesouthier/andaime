//! Tests that fail by chance are repaired, and the machine sees to it itself.
//!
//! The gate finds out that a test failed and passed on the very same files ([`super::chance`]). Such a
//! test costs everybody whole runs of the checks and hides what is really broken, so it becomes a task
//! at once, before other work, together with the others that are like it then. While the task is open
//! these tests hold nobody else up. When it landed, what was known of them is forgotten: one that
//! fails by chance again gets another task, up to [`super::chance::REPAIRS`]. No model is asked.
//!
//! A test that main itself fails is repaired in the same way, whether it is unlucky or broken: it guards
//! nothing as long as it fails, and nobody else is asked to see to it.

use super::chance::{self, Known, MOST_TESTS};
use crate::run::done::is_done;
use crate::run::pace::PLACES;
use crate::run::prove::add_task;
use crate::run::{Cluster, RunCtx, wait_while_paused};
use andaime_agent::Role;
use andaime_store::{NewTask, StoreError, TaskData, TaskRow, TaskState, now_ms};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Duration;

/// How often it looks at what the gate noted.
const EVERY: Duration = Duration::from_secs(120);
/// So many repairs are worked on at once, each of all the tests that were known when it was made. One that is
/// finished and waits for the gate takes nobody's time, and what fails since then does not wait for it.
const AT_ONCE: usize = 2;
/// So many are open at once with those in the gate.
const MOST_OPEN: usize = 5;
/// Checks that began before a repair landed still run the old tests: so long it counts as open.
const LAG_MS: i64 = 20 * 60_000;
/// Who made its tasks.
pub(crate) const FOR_TESTS: &str = "tests";

/// Has tests that fail by chance repaired, until the run ends.
pub async fn run_mender(ctx: RunCtx) {
    let mut events = ctx.events.subscribe();
    loop {
        if is_done(&ctx).await || !wait_while_paused(&ctx, &mut events).await {
            return;
        }
        if let Err(error) = go(&ctx, now_ms()).await {
            tracing::warn!(%error, "could not see to the tests that fail by chance");
        }
        tokio::select! {
            () = ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(EVERY) => {}
        }
    }
}

/// A test to repair.
struct Shaky {
    name: String,
    known: Known,
    /// The tasks it failed with lately.
    others: BTreeSet<String>,
}

impl Shaky {
    /// Its name as the check wrote it, numbers and all: whoever reads the task looks for that file.
    fn written(&self) -> &str {
        let line = self.known.last_said().lines().next().unwrap_or_default().trim();
        if chance::comparable(line).as_ref() == Some(&self.name) { line } else { &self.name }
    }

    /// The check it stands for, if it is one that hung and not a test.
    fn hangs(&self) -> Option<&str> {
        chance::hanging(&self.name)
    }
}

/// The tests that main fails and that the open task `id` alone repairs, one a line. Each test belongs to one repair,
/// so a task that has some is no other's duplicate.
///
/// Seen live: the overseer retired three repairs of a broken main as duplicates of a fourth, which had other tests.
/// Then they were used up, and main stayed red.
pub(in crate::run) async fn alone_repairs(ctx: &RunCtx, id: &str) -> Option<String> {
    let book = chance::read_book(ctx).await;
    let red = book.into_iter().filter(|(_, known)| known.is_red_with(id));
    let tests: Vec<String> =
        red.map(|(name, known)| format!("- {}", Shaky { name, known, others: BTreeSet::new() }.written())).collect();
    (!tests.is_empty()).then(|| tests.join("\n"))
}

/// Notes which repairs are over, and makes a task for the tests that need one.
async fn go(ctx: &RunCtx, now: i64) -> Result<(), StoreError> {
    settle(ctx, now).await?;
    chance::tell_given_up(ctx, now).await;
    let repairs = |tasks: Vec<TaskRow>| tasks.into_iter().filter(|t| t.data.created_by == FOR_TESTS);
    let open: Vec<TaskRow> = repairs(ctx.store.open_tasks(ctx.run_id).await?).collect();
    let at_work = open.iter().filter(|t| t.state != TaskState::Gate).count();
    if at_work >= AT_ONCE || open.len() >= MOST_OPEN {
        return Ok(());
    }
    let before: BTreeSet<String> = open.into_iter().map(|t| t.id).collect();
    let shaky = shaky(ctx).await;
    let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
    let Some(cluster) = ctx.settings.clusters.iter().find(builds).filter(|_| !shaky.is_empty()) else { return Ok(()) };
    let task = NewTask {
        key: "tests".into(),
        cluster: cluster.id.clone(),
        title: titled(&shaky),
        kind: "build".into(),
        priority: "path".into(),
        deps: Vec::new(),
        data: TaskData {
            description: told(&shaky),
            files: PLACES.map(str::to_owned).to_vec(),
            lease_mode: ctx.settings.lease_policy.mode(),
            created_by: FOR_TESTS.into(),
            ..TaskData::default()
        },
    };
    if !add_task(ctx, task).await? {
        return Ok(());
    }
    let new = repairs(ctx.store.open_tasks(ctx.run_id).await?).find(|t| !before.contains(&t.id));
    let Some(task) = new else { return Ok(()) };
    chance::change(ctx, |book| {
        for test in &shaky {
            book.entry(test.name.clone()).or_default().starts_repair(&task.id, now);
        }
    })
    .await;
    Ok(())
}

/// Ends the repairs whose tasks are over.
async fn settle(ctx: &RunCtx, now: i64) -> Result<(), StoreError> {
    let mut over: BTreeMap<String, bool> = BTreeMap::new();
    let book = chance::read_book(ctx).await;
    for id in book.values().filter_map(|known| known.repair.as_ref()).map(|r| &r.task).collect::<BTreeSet<_>>() {
        let task = ctx.store.task(id).await?;
        let landed = task.as_ref().filter(|t| t.state == TaskState::Merged);
        let runs_out = |t: &TaskRow| t.state.is_open() || now.saturating_sub(t.updated_at) < LAG_MS;
        if landed.or(task.as_ref().filter(|t| t.state.is_open())).is_none_or(|t| !runs_out(t)) {
            over.insert(id.clone(), landed.is_some());
        }
    }
    if over.is_empty() {
        return Ok(());
    }
    chance::change(ctx, |book| {
        for known in book.values_mut() {
            if let Some(landed) = known.repair.as_ref().and_then(|r| over.get(&r.task)).copied() {
                known.ends_repair(landed, now);
            }
        }
    })
    .await;
    Ok(())
}

/// The tests that need a repair, those that failed with the most tasks first.
async fn shaky(ctx: &RunCtx) -> Vec<Shaky> {
    let book = chance::read_book(ctx).await;
    let names: BTreeSet<String> = book.keys().cloned().collect();
    let mut elsewhere = chance::elsewhere(ctx, &[], &names, &book).await;
    let mut found: Vec<Shaky> = book
        .into_iter()
        .map(|(name, known)| Shaky { others: elsewhere.remove(&name).unwrap_or_default(), name, known })
        .filter(|test| test.known.wants_repair(test.others.len()))
        .collect();
    found.sort_by_key(|test| std::cmp::Reverse(test.others.len()));
    found.truncate(MOST_TESTS);
    found
}

fn titled(shaky: &[Shaky]) -> String {
    let red = shaky.iter().filter(|test| test.known.is_red()).count();
    let what = match red {
        0 => "by chance",
        all if all == shaky.len() => "on main",
        _ => "on main or by chance",
    };
    match shaky {
        [one] if one.hangs().is_some() => {
            format!("Repair what makes the check `{}` hang by chance", one.hangs().unwrap_or_default())
        }
        [one] => format!("Repair a test that fails {what}: {}", one.written()),
        many => format!("Repair {} tests that fail {what}", many.len()),
    }
}

/// What to know of a check that hung.
const HUNG: &str = "\n`HANGS` names a whole check and no test: it ran out of its time with nothing failed, and passed on the \
                    same files right after. Its last lines say what still ran, and for how many seconds each command had \
                    computed: one that ran long and hardly computed was waiting. First find the test that waits. Run the \
                    part of the check that stood still again and again, several copies beside each other, with a limit for \
                    each single test after which it says where it stands (`python3 -X faulthandler -m pytest -o \
                    faulthandler_timeout=60`, `go test -timeout 60s`, `node --test --test-timeout=60000`). Then end the \
                    cause: every wait for a program, a port, an answer or a lock gets an end and says what it waited for. \
                    Leave such a limit for each test in the check, so that the next one that hangs fails with its name \
                    within a minute or two and does not cost the whole time. For the proof at the end run the part that \
                    stood still.\n";

/// The task for them.
fn told(shaky: &[Shaky]) -> String {
    let red = shaky.iter().any(|test| test.known.is_red());
    let mut s = String::from(if red {
        "Main itself fails these tests, with nobody's change in it, or they fail by chance: they failed and then \
         passed on the very same files. Such a test guards nothing, costs whole runs of the checks and hides what is \
         really broken. (A `#` stands for a number.)\n"
    } else {
        "These tests fail by chance: each of them failed and then passed on the very same files. Every such failure \
         costs a whole run of the checks, and it hides what is really broken. (A `#` stands for a number.)\n"
    });
    s.push_str("No other open task has these tests: each belongs to one repair.\n");
    for test in shaky {
        let _ = write!(s, "\n- `{}`", test.written().replace('`', "'"));
        if test.known.is_red() {
            s.push_str(", on main itself");
        }
        if !test.others.is_empty() {
            let _ =
                write!(s, ", lately with {}", test.others.iter().map(String::as_str).collect::<Vec<_>>().join(", "));
        }
        let said = test.known.last_said();
        if !said.is_empty() {
            let _ = write!(s, ". The last time it said:\n\n```\n{}\n```", said.replace("```", "'''"));
        }
        for said in test.known.said_before() {
            let _ = write!(s, "\n\nBefore, it failed in another way:\n\n```\n{}\n```", said.replace("```", "'''"));
        }
        s.push('\n');
    }
    if red {
        s.push_str(
            "\nFirst run those of main on main as it is now, with nothing beside them. One that fails there each time \
             is broken: find the change that did it (`git log` for the files it is about), and repair the product, or \
             the test where the product is right and the test is out of date. One that passes alone fails for want of \
             time or for what it shares, like the others. One that fails in one way alone and in another in the whole \
             check has to pass both ways: run that too, and look for what the check hands to it, such as its settings.\n",
        );
    }
    if shaky.iter().any(|test| test.hangs().is_some()) {
        s.push_str(HUNG);
    }
    s.push_str(
        "\nFind out why each of them fails, and end the cause. Several often have the same one. Look for these, in this \
         order:\n\n\
         1. Time. The checks run beside ten other jobs, and everything takes several times as long as alone. Wait for \
         the thing itself (a port that answers, a file that is there, a line in the log) and not for a number of \
         seconds; where a limit has to be, let it be generous. What several tests build or start each for themselves, \
         do once before them.\n\
         2. What tests share: a folder two of them build in, a fixed port, a database, a file in the repository. Give \
         each its own.\n\
         3. An order that nobody promised: of tests, of rows, of events.\n\
         4. The product. If it is the product that races, repair the product, and leave the test.\n\n\
         Until your work is on main, a failure of these tests holds nobody else up, so they guard nothing meanwhile: \
         begin at once, and hand in what helps as soon as it does. Your own work has to pass them.\n\n\
         What has to stay as it is: each of them checks what it checked, and still fails when a change breaks what it is \
         about. Do not switch one off, drop it, weaken it or try it again until it passes.\n\n\
         Show that it worked: run each of them ten times in a row while several copies of it, or of the whole check, \
         run beside it, and say in your report how often it passed and what the cause was.",
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testkit::Kit;
    use serde_json::{Value, json};

    const LOGIN: &str = "FAIL: tests/test_login.py (exit #)";

    async fn book(kit: &Kit) -> Value {
        let text = kit.ctx.store.meta(&format!("chance.{}", kit.ctx.settings.project)).await.unwrap();
        serde_json::from_str(&text.unwrap()).unwrap()
    }

    async fn note(kit: &Kit, name: &str, with: Value) {
        let mut all = if kit.ctx.store.meta(&format!("chance.{}", kit.ctx.settings.project)).await.unwrap().is_some() {
            book(kit).await
        } else {
            json!({})
        };
        let known = all.as_object_mut().unwrap().entry(name).or_insert_with(|| json!({}));
        for (key, value) in with.as_object().unwrap() {
            known[key] = value.clone();
        }
        known["at"] = json!(now_ms());
        kit.ctx.store.set_meta(&format!("chance.{}", kit.ctx.settings.project), &all.to_string()).await.unwrap();
    }

    async fn tasks(kit: &Kit) -> Vec<TaskRow> {
        let mut tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        tasks.retain(|t| t.data.created_by == FOR_TESTS);
        tasks
    }

    #[tokio::test]
    async fn what_main_fails_is_repaired_at_once_even_if_it_never_passed() {
        let kit = Kit::new().await;
        let out = andaime_core::ToolOutput::ok(format!("{}\n  AssertionError: 500 != 200", LOGIN.replace('#', "1")));
        chance::main_failed(&kit.ctx, "ci", &out).await;
        go(&kit.ctx, now_ms()).await.unwrap();
        let made = tasks(&kit).await;
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].title, "Repair a test that fails on main: FAIL: tests/test_login.py (exit 1)");
        let says = &made[0].data.description;
        assert!(says.contains("on main itself") && says.contains("500 != 200") && says.contains("`git log`"), "{says}");

        // By itself another case of it fails: whoever repairs it has to know of both.
        let by_itself =
            "FAIL: tests/test_login.py (exit 1)\n  FAIL: test_door (tests.test_login.Login.test_door)\n  Refused";
        chance::main_failed(&kit.ctx, "ci", &andaime_core::ToolOutput::ok(by_itself)).await;
        let known: Known = serde_json::from_value(book(&kit).await[LOGIN].clone()).unwrap();
        let says = told(&[Shaky { name: LOGIN.into(), known, others: BTreeSet::new() }]);
        assert!(says.contains("test_door") && says.contains("another way:\n\n```\nFAIL"), "{says}");
        assert!(says.contains("500 != 200"), "{says}");

        // Its check passes again without it: once may be luck, and then nothing is left of it.
        kit.ctx.store.set_task_state(&made[0].id, TaskState::Replaced, None).await.unwrap();
        for _ in 0..2 {
            chance::passed(&kit.ctx, "style").await;
            chance::passed(&kit.ctx, "ci").await;
        }
        assert_eq!(book(&kit).await[LOGIN]["red"]["passes"], json!(2));
        go(&kit.ctx, now_ms() + 2 * LAG_MS).await.unwrap();
        assert_eq!(tasks(&kit).await.len(), 1, "nobody is asked while it may be over");
        chance::passed(&kit.ctx, "ci").await;
        assert_eq!(book(&kit).await[LOGIN]["red"], Value::Null);
    }

    #[tokio::test]
    async fn a_broken_main_is_never_left_to_nobody() {
        let kit = Kit::new().await;
        let mut events = kit.ctx.events.subscribe();
        let mut asked = || std::iter::from_fn(|| events.try_recv().ok()).filter(is_question).count();
        let out = andaime_core::ToolOutput::ok("FAIL: tests/test_a24_login.py (exit 1)\n  AssertionError: 500 != 200");
        chance::main_failed(&kit.ctx, "ci", &out).await;
        for n in 1..=chance::REPAIRS {
            go(&kit.ctx, now_ms()).await.unwrap();
            let made = tasks(&kit).await;
            assert_eq!(made.len(), usize::try_from(n).unwrap());
            let last = made.last().unwrap();
            assert!(last.title.ends_with("tests/test_a24_login.py (exit 1)"), "the file as it is: {}", last.title);
            let alone = alone_repairs(&kit.ctx, &last.id).await;
            assert_eq!(alone.as_deref(), Some("- FAIL: tests/test_a24_login.py (exit 1)"));
            assert_eq!(asked(), 0, "somebody has it");
            kit.ctx.store.set_task_state(&last.id, TaskState::Replaced, None).await.unwrap();
        }
        // Main is not run again for the same files: the machine sees by itself that nobody has it any more.
        go(&kit.ctx, now_ms()).await.unwrap();
        go(&kit.ctx, now_ms()).await.unwrap();
        assert_eq!((tasks(&kit).await.len(), asked()), (3, 1), "then the overseer hears of it, once");
        assert_eq!(alone_repairs(&kit.ctx, &tasks(&kit).await[2].id).await, None);
    }

    fn is_question(event: &crate::run::RunEvent) -> bool {
        matches!(event, crate::run::RunEvent::Escalation { reason, .. } if reason.contains("test_a#_login"))
    }

    #[tokio::test]
    async fn a_check_that_hangs_now_and_then_is_repaired_too() {
        let kit = Kit::new().await;
        let last = "==> e2e tests\n[still running when the time was over: python3 -m pytest (883 s, computing for 2)]";
        note(&kit, "HANGS: ci", json!({"passed": 1, "said": last})).await;
        go(&kit.ctx, now_ms()).await.unwrap();
        assert!(tasks(&kit).await.is_empty(), "once the worker may have been busy");
        note(&kit, "HANGS: ci", json!({"passed": 2})).await;
        go(&kit.ctx, now_ms()).await.unwrap();
        let made = tasks(&kit).await;
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].title, "Repair what makes the check `ci` hang by chance");
        let says = &made[0].data.description;
        assert!(says.contains("computing for 2") && says.contains("faulthandler_timeout"), "{says}");
        note(&kit, LOGIN, json!({"passed": 2})).await;
        go(&kit.ctx, now_ms()).await.unwrap();
        let says = &tasks(&kit).await[1].data.description;
        assert!(says.contains(LOGIN) && !says.contains("HANGS"), "a test that fails is told as ever: {says}");
    }

    #[tokio::test]
    async fn a_repair_that_waits_for_the_gate_keeps_no_other_waiting() {
        let kit = Kit::new().await;
        let fails = |n: usize| {
            let test = ["login", "menu", "price", "cart", "search", "guide", "about"][n];
            andaime_core::ToolOutput::ok(format!("FAIL: tests/test_{test}.py (exit 1)\n  AssertionError: {test}"))
        };
        for n in 0..3 {
            chance::main_failed(&kit.ctx, "ci", &fails(n)).await;
            go(&kit.ctx, now_ms()).await.unwrap();
        }
        assert_eq!(tasks(&kit).await.len(), AT_ONCE, "the third waits for one of them");
        for n in 3..7 {
            for task in tasks(&kit).await {
                kit.ctx.store.set_task_state(&task.id, TaskState::Gate, None).await.unwrap();
            }
            chance::main_failed(&kit.ctx, "ci", &fails(n)).await;
            go(&kit.ctx, now_ms()).await.unwrap();
        }
        let made = tasks(&kit).await;
        assert_eq!(made.len(), MOST_OPEN);
        let third = &made[AT_ONCE].data.description;
        assert!(third.contains("test_price") && third.contains("test_cart"), "both that failed meanwhile: {third}");
    }

    #[tokio::test]
    async fn tests_that_fail_by_chance_become_one_task_and_are_as_good_as_new_after_it() {
        let kit = Kit::new().await;
        let now = now_ms();
        go(&kit.ctx, now).await.unwrap();
        assert!(tasks(&kit).await.is_empty());
        note(&kit, LOGIN, json!({"passed": 2, "said": "FAIL: tests/test_login.py\n  TimeoutExpired: 180 s"})).await;
        note(&kit, "FAIL: tests/test_menu.py (exit #)", json!({"passed": 7, "failed": 3})).await;
        note(&kit, "FAIL: tests/test_once.py (exit #)", json!({"passed": 1})).await;
        note(&kit, "FAIL: typecheck", json!({"failed": 3})).await;
        go(&kit.ctx, now).await.unwrap();
        go(&kit.ctx, now).await.unwrap();
        let first = tasks(&kit).await;
        assert_eq!(first.len(), 1);
        assert_eq!(
            (first[0].title.as_str(), first[0].priority.as_str()),
            ("Repair 2 tests that fail by chance", "path")
        );
        let says = &first[0].data.description;
        assert!(says.contains(LOGIN) && says.contains("test_menu") && says.contains("TimeoutExpired: 180 s"), "{says}");
        assert!(
            !says.contains("test_once") && !says.contains("typecheck"),
            "once is no proof, and a rule is none: {says}"
        );
        assert_eq!(book(&kit).await[LOGIN]["repair"]["task"], json!(first[0].id));

        // It lands. What was known before is forgotten once nothing runs the old test any more.
        kit.ctx.store.set_task_state(&first[0].id, TaskState::Merged, None).await.unwrap();
        go(&kit.ctx, now).await.unwrap();
        assert_eq!(book(&kit).await[LOGIN]["repair"]["task"], json!(first[0].id));
        go(&kit.ctx, now + 2 * LAG_MS).await.unwrap();
        let known = book(&kit).await[LOGIN].clone();
        assert_eq!((&known["repair"], &known["passed"], &known["repairs"]), (&Value::Null, &json!(0), &json!(1)));
        assert_eq!(tasks(&kit).await.len(), 1);

        // One that does not help is asked for again, not for ever. One that is dropped forgets nothing.
        for n in 2..=chance::REPAIRS + 1 {
            note(&kit, LOGIN, json!({"passed": 2})).await;
            go(&kit.ctx, now + 2 * LAG_MS).await.unwrap();
            let tasks = tasks(&kit).await;
            assert_eq!(tasks.len(), usize::try_from(n.min(chance::REPAIRS)).unwrap());
            kit.ctx.store.set_task_state(&tasks.last().unwrap().id, TaskState::Replaced, None).await.unwrap();
        }
    }
}
