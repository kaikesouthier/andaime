//! The pace of the checks: the machine sees how long each of the project's checks takes, and has a
//! slow one made faster.
//!
//! Every finished task waits for the checks twice: by itself, and with the others when it lands. A
//! check grows with every test somebody adds, and no agent sees that, for each knows one run of it.
//! So the gate notes how long a check took that passed, and which parts of it took longest by its
//! own words. One that is slow in the middle of its last runs becomes one task. Once that is over
//! the check is measured anew, and asked about again if it is slow still. No model is asked.
//!
//! A planner may put such a task behind others. Seen live: it made one that only measures of it, behind
//! two repairs that waited for the slow check themselves, and nobody made the check faster for a day. So
//! one that waits keeps nobody from being asked anew.

use super::done::is_done;
use super::gate::{again, counts};
use super::prove::add_task;
use super::{Check, Cluster, RunCtx, wait_while_paused};
use crate::git::MAIN;
use andaime_agent::Role;
use andaime_core::{LEFT_RUNNING, ToolOutput};
use andaime_store::{NewTask, StoreError, TaskData, TaskRow, TaskState, now_ms};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;
use tokio::sync::Mutex;

/// How often it looks at what the gate noted.
const EVERY: Duration = Duration::from_secs(300);
/// A check is slow from here on.
const SLOW_MS: u64 = 4 * 60_000;
/// So many runs say how long it takes; one alone may have shared its worker with much else.
const RUNS: usize = 6;
/// The runs it remembers.
const KEPT: usize = 20;
/// So many tasks for the same check, one after the other. What is slow then is asked about again only
/// after a rest: it grows on, and somebody else may see what these did not.
const TELLS: u32 = 3;
const REST_MS: i64 = 12 * 3_600_000;
/// The most parts named, and the most of a line that names one.
const PARTS: usize = 12;
const PART_CHARS: usize = 160;
/// How much is kept of what a run left running.
const LEFT_CHARS: usize = 400;
/// Who made its tasks.
const FOR_PACE: &str = "pace";
/// Where checks usually are, and what they are set up with. The task may ask for more.
pub(super) const PLACES: [&str; 12] = [
    "ci*",
    "ci/**",
    "scripts/**",
    "tools/**",
    "**/test*/**",
    "**/*test*",
    "**/*spec*",
    "Makefile",
    "justfile",
    "**/package.json",
    "**/pyproject.toml",
    "**/*.config.*",
];

/// What is known of one check.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Pace {
    /// How long its last runs took, the newest last, since the last task for it ended.
    runs: Vec<u64>,
    /// The parts of the last run that took longest, as the check wrote them.
    parts: Vec<String>,
    /// What the last run left running that took much, as the worker names it.
    left: String,
    /// How many tasks were made for it.
    told: u32,
    /// The last of them is not over yet, as far as known.
    asked: bool,
    /// When the last of them was made, and how long the check took each time.
    at: i64,
    before: Vec<u64>,
    /// What the last run showed of its tests.
    seen: Option<Seen>,
}

/// What the output of a run shows of the tests that ran, by the runners' own sums.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    /// The tests in all sums, how many sums there are, and the tests in the last one.
    tests: u32,
    sums: usize,
    last: u32,
    /// Something of the output was left out.
    cut: bool,
}

impl Seen {
    /// `None` where no runner says how many tests ran.
    fn of(out: &ToolOutput) -> Option<Self> {
        let ran: Vec<u32> = counts::each(&out.content).iter().map(|c| c.passed.saturating_add(c.failed)).collect();
        let tests = ran.iter().fold(0u32, |sum, n| sum.saturating_add(*n));
        (tests > 0).then(|| Self { tests, sums: ran.len(), last: ran.last().copied().unwrap_or(0), cut: out.truncated })
    }

    /// Whether a run that shows this came to its end, as the one did that shows `whole`. Of an output that was cut
    /// the end says that, and that about as much of it is there.
    fn is_all_of(self, whole: Self) -> bool {
        let most = |n: u32, of: u32, percent: u64| u64::from(n) * 100 >= u64::from(of) * percent;
        if self.cut || whole.cut {
            most(self.last, whole.last, 90) && most(self.tests, whole.tests, 80)
        } else {
            self.sums >= whole.sums && most(self.tests, whole.tests, 98)
        }
    }
}

impl Pace {
    /// How long it takes in the middle of its runs, once enough are known.
    fn middle(&self) -> Option<u64> {
        let mut runs = self.runs.clone();
        runs.sort_unstable();
        (runs.len() >= RUNS).then(|| runs.get(runs.len() / 2).copied()).flatten()
    }
}

impl Pace {
    /// Whether it takes minutes, by what is known: its runs since the last task for it, or the last ones before.
    fn is_slow(&self) -> bool {
        let mut runs = self.runs.clone();
        runs.sort_unstable();
        runs.get(runs.len() / 2).or(self.before.last()).is_some_and(|took| *took >= SLOW_MS)
    }
}

/// By the check's name.
type Book = BTreeMap<String, Pace>;

/// The gate notes runs while the task for a check is made.
static WRITES: Mutex<()> = Mutex::const_new(());

fn book_key(ctx: &RunCtx) -> String {
    format!("pace.{}", ctx.settings.project)
}

/// Changes the book, and stores it if that changed anything.
async fn change<T>(ctx: &RunCtx, with: impl FnOnce(&mut Book) -> T) -> Result<T, StoreError> {
    let _one = WRITES.lock().await;
    let text = ctx.store.meta(&book_key(ctx)).await?;
    let mut book: Book = text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let before = book.clone();
    let out = with(&mut book);
    if book != before {
        let text = serde_json::to_string(&book).map_err(|_| StoreError::Encode("how long the checks take"))?;
        ctx.store.set_meta(&book_key(ctx), &text).await?;
    }
    Ok(out)
}

/// Notes that the check `name` passed at its first try after `took_ms`, and wrote `out`.
pub(super) async fn note(ctx: &RunCtx, name: &str, took_ms: u64, out: &ToolOutput) {
    let (output, seen) = (out.content.as_str(), Seen::of(out));
    let parts = if took_ms >= SLOW_MS { slowest(output, took_ms) } else { Vec::new() };
    let left = left_running(output).unwrap_or_default();
    let known = |name: &str| ctx.settings.checks.iter().any(|c| c.name == name);
    let noted = change(ctx, |book| {
        book.retain(|name, _| known(name));
        if !known(name) {
            return;
        }
        let pace = book.entry(name.to_owned()).or_default();
        pace.runs.push(took_ms);
        let old = pace.runs.len().saturating_sub(KEPT);
        pace.runs.drain(..old);
        pace.parts = parts;
        pace.left = left;
        pace.seen = seen;
    });
    if let Err(error) = noted.await {
        tracing::warn!(check = name, %error, "could not note how long a check took");
    }
}

/// Whether the check `name`, which failed with `out`, ran all of its tests, by what the last run that passed says of
/// them. Where nothing is known, it did not.
pub(super) async fn ran_all(ctx: &RunCtx, name: &str, out: &ToolOutput) -> bool {
    let whole = match ctx.store.meta(&book_key(ctx)).await {
        Ok(text) => {
            let book: Book = text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            book.get(name).and_then(|pace| pace.seen)
        }
        Err(error) => {
            tracing::warn!(%error, "could not read how many tests a check has");
            None
        }
    };
    whole.is_some_and(|whole| Seen::of(out).is_some_and(|seen| seen.is_all_of(whole)))
}

/// The checks of the project that take minutes. A store that cannot be read knows of none.
pub(super) async fn slow(ctx: &RunCtx) -> Vec<String> {
    match ctx.store.meta(&book_key(ctx)).await {
        Ok(text) => {
            let book: Book = text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            book.into_iter().filter(|(_, pace)| pace.is_slow()).map(|(name, _)| name).collect()
        }
        Err(error) => {
            tracing::warn!(%error, "could not read how long the checks take");
            Vec::new()
        }
    }
}

/// Has slow checks made faster, until the run ends.
pub async fn run_pacer(ctx: RunCtx) {
    let mut events = ctx.events.subscribe();
    loop {
        if is_done(&ctx).await || !wait_while_paused(&ctx, &mut events).await {
            return;
        }
        if let Err(error) = go(&ctx).await {
            tracing::warn!(%error, "could not see how long the checks take");
        }
        tokio::select! {
            () = ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(EVERY) => {}
        }
    }
}

/// Makes a task for the slowest check, if one is slow and no such task is open.
async fn go(ctx: &RunCtx) -> Result<(), StoreError> {
    let at_work = |t: &TaskRow| t.data.created_by == FOR_PACE && t.state != TaskState::Waiting;
    if ctx.store.open_tasks(ctx.run_id).await?.iter().any(at_work) {
        return Ok(());
    }
    let slow = change(ctx, |book| {
        for pace in book.values_mut().filter(|pace| pace.asked) {
            // Its task is over: what was measured before says nothing about now.
            (pace.asked, pace.runs) = (false, Vec::new());
        }
        let slow = |(name, pace): (&String, &Pace)| {
            let may = pace.told < TELLS || now_ms().saturating_sub(pace.at) >= REST_MS;
            let middle = pace.middle().filter(|ms| *ms >= SLOW_MS && may)?;
            let check = ctx.settings.checks.iter().find(|c| c.name == *name)?;
            Some((middle, check, pace.clone()))
        };
        book.iter().filter_map(slow).max_by_key(|(middle, ..)| *middle)
    });
    let Some((middle, check, pace)) = slow.await? else { return Ok(()) };
    let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
    let Some(cluster) = ctx.settings.clusters.iter().find(builds) else { return Ok(()) };
    let mut description = told(check, middle, &pace);
    if !again::takes(ctx, &check.command, MAIN).await {
        description.push_str(&in_part());
    }
    let task = NewTask {
        key: "pace".into(),
        cluster: cluster.id.clone(),
        title: format!("Make the check `{}` faster: it takes {}", check.name, spelled(middle)),
        kind: "build".into(),
        priority: "high".into(),
        deps: Vec::new(),
        data: TaskData {
            description,
            files: PLACES.map(str::to_owned).to_vec(),
            lease_mode: ctx.settings.lease_policy.mode(),
            created_by: FOR_PACE.into(),
            ..TaskData::default()
        },
    };
    if add_task(ctx, task).await? {
        change(ctx, |book| {
            if let Some(pace) = book.get_mut(&check.name) {
                (pace.asked, pace.told, pace.at) = (true, pace.told.saturating_add(1), now_ms());
                pace.before.push(middle);
                let old = pace.before.len().saturating_sub(KEPT);
                pace.before.drain(..old);
            }
        })
        .await?;
    }
    Ok(())
}

/// The task for a slow check.
fn told(check: &Check, middle: u64, pace: &Pace) -> String {
    let most = pace.runs.iter().max().copied().unwrap_or(middle);
    let mut s = format!(
        "The project's check `{}` takes {} in the middle of its last {} runs that passed, and {} at most. Every \
         finished task waits for it twice, by itself and together with the others when it lands, so it slows down \
         everybody. The command is `{}`.\n\n",
        check.name,
        spelled(middle),
        pace.runs.len(),
        spelled(most),
        check.command.trim()
    );
    if pace.parts.is_empty() {
        s.push_str("It does not say how long its parts take. Have it print that first, one line a part.\n");
    } else {
        s.push_str("What took longest in the last run, in its own words:\n\n");
        for part in &pace.parts {
            let _ = writeln!(s, "- `{}`", part.replace('`', "'"));
        }
    }
    if !pace.left.is_empty() {
        let _ = write!(
            s,
            "\nWhen the last run was over, programs that it had started were still running and had to be killed: \
             `{}`. They took processors and memory from every part that came after them. Most often a test ends only \
             the program it started, and what that one started goes on. End what a test starts down to the last \
             process, by its process group or session, also when the test fails or runs out of time, and have the \
             check itself look after each part whether something of it still runs.\n",
            pace.left.replace('`', "'")
        );
    }
    if pace.told > 0 {
        let took: Vec<String> = pace.before.iter().map(|ms| spelled(*ms)).collect();
        let took = if took.is_empty() { String::new() } else { format!(" when it took {}", took.join(", then ")) };
        let times = if pace.told == 1 { "once".into() } else { format!("{} times", pace.told) };
        let _ = write!(
            s,
            "\nThis was asked for {times} before{took}. Small savings do not get it there. Look at what the slowest \
             parts have in common: most often each of them makes the same thing for itself, such as a build of the \
             whole product. Change how they are put together, so that it is made once, before them, and all use it.\n"
        );
    }
    let _ = write!(
        s,
        "\nGet it under {} without checking less. Look for these, in this order:\n\n\
         1. What several parts do each for themselves, such as building the same thing or installing the same \
         packages. Do it once before them, and let them share what comes out.\n\
         2. One part that takes longer than all the others need side by side. Split it.\n\
         3. Waiting: fixed sleeps, time limits that are waited out, downloads that could be kept.\n\n\
         What has to stay as it is: every test runs, checks what it checked, and still fails when a change breaks \
         what it is about. Shared things are made from the files being checked, never from an older run. Do not \
         drop, skip or weaken a test, do not move one out of this check, and do not add a limit that fails a run \
         for being slow.\n\n\
         It waits for nobody: neither a red main nor somebody's repair of a test stands in its way, for those wait \
         for this check as well. A report of what is slow is not enough: hand in the change.\n\n\
         Time the parts you change before and after, and say both in your report. If one change does not get it \
         there, hand in the one that helps most: the machine measures again, and asks for the rest.",
        spelled(SLOW_MS)
    );
    s
}

/// What a slow check is asked for that runs in full whenever one of its tests failed: see [`again`].
fn in_part() -> String {
    format!(
        "\n\nOne more thing saves much: when this check fails, it runs again on the same files and on main, to see \
         whose fault that is, and each time all of it for a test or two. Let it understand the environment variable \
         `{only}`, a list of test files with a space between them, as this check names them where they fail. With it \
         only those run, just as they do in the whole run and with what they need made before them, and what is no \
         test runs as always. A name it does not know fails. Without it, or when it is empty, everything runs. The \
         machine sets it once the command or its script mentions it. That works only if the check goes on after a \
         failure and names the file of each one.",
        only = again::ONLY
    )
}

/// The greediest programs that a check left running, of the last line in `output` that names some.
fn left_running(output: &str) -> Option<String> {
    let of = |line: &str| Some(line.split_once(LEFT_RUNNING)?.1.split_once(": ")?.1.trim_end_matches(']').to_owned());
    output.lines().rev().find_map(of).map(|left| left.chars().take(LEFT_CHARS).collect())
}

/// `8 min 24 s`.
fn spelled(ms: u64) -> String {
    let secs = ms.saturating_add(500) / 1000;
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

/// The lines of `output` that name the parts which took longest. What took a hundredth of the whole
/// is no matter, and what took nearly all of it is the whole.
fn slowest(output: &str, whole: u64) -> Vec<String> {
    let mut parts: Vec<(u64, String)> = Vec::new();
    for line in output.lines().filter(|line| !line.contains(LEFT_RUNNING)) {
        let Some(ms) = spent(line) else { continue };
        if ms < whole / 100 || ms > whole / 100 * 95 {
            continue;
        }
        let line: String = line.trim().chars().take(PART_CHARS).collect();
        if !parts.iter().any(|(_, known)| *known == line) {
            parts.push((ms, line));
        }
    }
    parts.sort_by_key(|(ms, _)| std::cmp::Reverse(*ms));
    parts.into_iter().take(PARTS).map(|(_, line)| line).collect()
}

/// The last span of time that a line names, in milliseconds: `145.20s`, `5.2 s`, `2m13s`, `850 ms`.
fn spent(line: &str) -> Option<u64> {
    let line = line.replace(['(', ')', '[', ']', ',', '=', '|'], " ");
    let mut words = line.split_whitespace().map(|w| w.trim_end_matches(['.', ';', ':'])).peekable();
    let (mut last, mut minutes) = (None, None::<u64>);
    while let Some(word) = words.next() {
        let Some((thousandths, unit)) = amount(word) else {
            minutes = None;
            continue;
        };
        let unit = if unit.is_empty() { words.next_if(|w| amount(w).is_none()).unwrap_or_default() } else { unit };
        let more = minutes.take().unwrap_or(0);
        last = match unit {
            "ms" | "msec" | "millisecond" | "milliseconds" => Some(thousandths / 1000),
            "s" | "sec" | "secs" | "second" | "seconds" => Some(more.saturating_add(thousandths)),
            "min" | "mins" | "minute" | "minutes" => {
                let whole = thousandths.saturating_mul(60);
                minutes = Some(whole);
                Some(whole)
            }
            // Alone it may be a distance: it counts with the seconds after it.
            "m" => {
                minutes = Some(thousandths.saturating_mul(60));
                last
            }
            _ => match unit.strip_prefix('m').and_then(amount) {
                Some((secs, "s")) => Some(thousandths.saturating_mul(60).saturating_add(secs)),
                _ => last,
            },
        };
    }
    last
}

/// A number at the start of a word, in thousandths, and what follows it.
fn amount(word: &str) -> Option<(u64, &str)> {
    let end = word.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(word.len());
    let (number, unit) = word.split_at_checked(end)?;
    let (whole, part) = number.split_once('.').unwrap_or((number, ""));
    let part: String = part.chars().chain("000".chars()).take(3).collect();
    let thousandths = whole.parse::<u64>().ok()?.checked_mul(1000)?.checked_add(part.parse().ok()?)?;
    Some((thousandths, unit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::RunSettings;
    use crate::run::plan::testkit::Kit;
    use std::sync::Arc;

    #[test]
    fn a_line_says_how_long_its_part_took() {
        for (line, ms) in [
            ("TIME: tests/test_a5.py 145.20s", 145_200),
            ("  Ran 450 tests in 217.044s", 217_044),
            ("PASS src/cart.test.ts (5.2 s)", 5_200),
            ("test pays_once ... ok [850 ms]", 850),
            ("built in 2m13s", 133_000),
            ("built in 2m 13.5s.", 133_500),
            ("took 3 min 5 s", 185_000),
            ("took 3 minutes", 180_000),
            ("step 2 of 3: 0.01s, then 12 seconds", 12_000),
        ] {
            assert_eq!(spent(line), Some(ms), "{line}");
        }
        for line in ["", "ok 12 passed", "listening on 3000", "a cable of 5 m", "v1.2.3 is out", "s 5", "1.2.3s"] {
            assert_eq!(spent(line), None, "{line}");
        }
    }

    #[test]
    fn the_longest_parts_come_first_without_the_whole_and_what_is_no_matter() {
        let output = "TIME: a 0.2s\nTIME: b 140.8s\nTIME: b 140.8s\nTIME: c 339s\nnothing\nTOTAL: 499s\n";
        assert_eq!(slowest(output, 500_000), ["TIME: c 339s", "TIME: b 140.8s"]);
        let many: String = (100..200).map(|n| format!("part{n} {n}s\n")).collect();
        let parts = slowest(&many, 500_000);
        assert_eq!((parts.len(), parts.first().map(String::as_str)), (PARTS, Some("part199 199s")));
        assert_eq!(
            (spelled(504_000), spelled(240_000), spelled(9_600)),
            ("8 min 24 s".into(), "4 min".into(), "10 s".into())
        );
    }

    async fn kit() -> Kit {
        let mut kit = Kit::new().await;
        let check = |name: &str| Check { name: name.into(), command: format!("sh ./{name}.sh"), ..Check::default() };
        let settings = RunSettings { checks: vec![check("ci"), check("lint")], ..(*kit.ctx.settings).clone() };
        kit.ctx.settings = Arc::new(settings);
        kit
    }

    async fn tasks(kit: &Kit) -> Vec<TaskRow> {
        let mut tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        tasks.retain(|t| t.data.created_by == FOR_PACE);
        tasks
    }

    async fn passed(kit: &Kit, name: &str, secs: u64, times: usize) {
        for _ in 0..times {
            note(&kit.ctx, name, secs * 1000, &ToolOutput::ok("TIME: the panel is built 140.10s")).await;
        }
    }

    #[tokio::test]
    async fn what_takes_minutes_is_known_also_after_its_task() {
        let kit = kit().await;
        assert!(slow(&kit.ctx).await.is_empty());
        passed(&kit, "lint", 20, 3).await;
        passed(&kit, "ci", 900, 1).await;
        assert_eq!(slow(&kit.ctx).await, ["ci"]);
        let forgets = |book: &mut Book| {
            let ci = book.get_mut("ci").unwrap();
            (ci.runs, ci.before) = (Vec::new(), vec![900_000]);
        };
        change(&kit.ctx, forgets).await.unwrap();
        assert_eq!(slow(&kit.ctx).await, ["ci"], "no run is known since");
        passed(&kit, "ci", 60, 3).await;
        assert!(slow(&kit.ctx).await.is_empty(), "the task made it faster");
    }

    #[tokio::test]
    async fn a_slow_check_becomes_one_task_at_a_time_and_is_measured_anew_after_it() {
        let kit = kit().await;
        passed(&kit, "ci", 504, RUNS - 1).await;
        passed(&kit, "lint", 20, RUNS).await;
        passed(&kit, "gone", 900, RUNS).await;
        go(&kit.ctx).await.unwrap();
        assert!(tasks(&kit).await.is_empty(), "too few runs of `ci`, `lint` is quick, and there is no `gone`");

        passed(&kit, "ci", 1020, 1).await;
        go(&kit.ctx).await.unwrap();
        go(&kit.ctx).await.unwrap();
        let first = tasks(&kit).await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].title, "Make the check `ci` faster: it takes 8 min 24 s");
        let says = &first[0].data.description;
        for what in
            ["last 6 runs", "17 min at most", "`sh ./ci.sh`", "- `TIME: the panel is built 140.10s`", "under 4 min"]
        {
            assert!(says.contains(what), "{what}: {says}");
        }

        // It is merged: only what runs from now on counts.
        passed(&kit, "ci", 504, RUNS).await;
        kit.ctx.store.set_task_state(&first[0].id, TaskState::Merged, None).await.unwrap();
        go(&kit.ctx).await.unwrap();
        assert_eq!(tasks(&kit).await.len(), 1);
        passed(&kit, "ci", 200, RUNS).await;
        go(&kit.ctx).await.unwrap();
        assert_eq!(tasks(&kit).await.len(), 1, "it is fast enough now");

        // It grows again, and what does not help is not asked for for ever.
        for n in 2..=TELLS + 1 {
            passed(&kit, "ci", 600, KEPT).await;
            go(&kit.ctx).await.unwrap();
            let tasks = tasks(&kit).await;
            assert_eq!(tasks.len(), usize::try_from(n.min(TELLS)).unwrap());
            for task in &tasks {
                kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
            }
            go(&kit.ctx).await.unwrap();
        }

        // Half a day later it is, and whoever does it hears what the others brought.
        passed(&kit, "ci", 480, KEPT).await;
        change(&kit.ctx, |book| book.get_mut("ci").unwrap().at -= REST_MS).await.unwrap();
        go(&kit.ctx).await.unwrap();
        let tasks = tasks(&kit).await;
        assert_eq!(tasks.len(), usize::try_from(TELLS + 1).unwrap());
        let says = &tasks.last().unwrap().data.description;
        assert!(says.contains("asked for 3 times before when it took 8 min 24 s, then 10 min, then 10 min."), "{says}");
        assert!(!first[0].data.description.contains("before when"), "{}", first[0].data.description);
    }

    #[tokio::test]
    async fn what_a_check_left_running_is_told_and_is_none_of_its_parts() {
        let kit = kit().await;
        let left = |more: &str| format!("TIME: the panel is built 140.10s\nok\n{LEFT_RUNNING}{more}]\n");
        let greedy = "; the greediest of them: next-server (v1) (562 s of processor time, 4727 MB)";
        for (more, named) in [(greedy, true), ("", false)] {
            for _ in 0..RUNS {
                note(&kit.ctx, "ci", 900_000, &ToolOutput::ok(left(more))).await;
            }
            let book: Book =
                serde_json::from_str(&kit.ctx.store.meta(&book_key(&kit.ctx)).await.unwrap().unwrap()).unwrap();
            assert_eq!(book["ci"].parts, ["TIME: the panel is built 140.10s"]);
            let ci = kit.ctx.settings.checks.iter().find(|c| c.name == "ci").unwrap();
            let says = told(ci, 900_000, &book["ci"]);
            let tells = says.contains("had to be killed: `next-server (v1) (562 s of processor time, 4727 MB)`");
            assert_eq!(tells, named, "{says}");
        }
    }

    #[tokio::test]
    async fn one_that_was_put_behind_others_keeps_nobody_from_being_asked() {
        let kit = kit().await;
        passed(&kit, "ci", 504, RUNS).await;
        go(&kit.ctx).await.unwrap();
        let first = tasks(&kit).await[0].id.clone();
        kit.ctx.store.set_task_state(&first, TaskState::Waiting, None).await.unwrap();
        go(&kit.ctx).await.unwrap();
        assert_eq!(tasks(&kit).await.len(), 1, "it is measured anew first");
        passed(&kit, "ci", 504, RUNS).await;
        go(&kit.ctx).await.unwrap();
        go(&kit.ctx).await.unwrap();
        assert_eq!(tasks(&kit).await.len(), 2);
    }

    /// Seen live: a check of a quarter of an hour ran twice more for each test that failed.
    #[tokio::test]
    async fn one_that_always_runs_in_full_is_asked_to_run_what_failed_alone() {
        for (command, asked) in [("make test", true), ("make test ONLY=\"$CHECK_ONLY\"", false)] {
            let mut kit = kit().await;
            let check = Check { name: "ci".into(), command: command.into(), ..Check::default() };
            kit.ctx.settings = Arc::new(RunSettings { checks: vec![check], ..(*kit.ctx.settings).clone() });
            passed(&kit, "ci", 504, RUNS).await;
            go(&kit.ctx).await.unwrap();
            let says = tasks(&kit).await.remove(0).data.description;
            assert_eq!(says.contains("`CHECK_ONLY`, a list of test files"), asked, "{says}");
        }
    }

    #[test]
    fn a_check_that_does_not_name_its_parts_is_asked_to() {
        let check = Check { name: "ci".into(), command: "make test".into(), ..Check::default() };
        let text = told(&check, 300_000, &Pace { runs: vec![300_000; RUNS], ..Pace::default() });
        assert!(text.contains("Have it print that first") && !text.contains("in its own words"), "{text}");
    }

    #[test]
    fn a_run_that_failed_ran_all_its_tests_if_it_says_so() {
        let seen = |text: &str, cut: bool| Seen::of(&ToolOutput { truncated: cut, ..ToolOutput::ok(text) });
        let (cargo, one) = ("test result: ok. 90 passed; 0 failed", "test result: FAILED. 89 passed; 1 failed");
        let docs = "test result: ok. 4 passed; 0 failed";
        let whole = seen(&format!("{cargo}\n{docs}"), false).unwrap();
        assert!(seen(&format!("{one}\n{docs}"), false).unwrap().is_all_of(whole));
        assert!(!seen(one, false).unwrap().is_all_of(whole), "it stopped at the first that failed");
        assert_eq!(seen("FAIL: a_test.py", false), None);
        // Of a long output the start and the end are there, and what failed takes some of the room.
        let whole = seen(&format!("{cargo}\n{cargo}\n{docs}"), true).unwrap();
        assert!(seen(&format!("{one}\n{one}\n{docs}"), true).unwrap().is_all_of(whole));
        assert!(!seen(&format!("{one}\n{docs}"), true).unwrap().is_all_of(whole), "half of it is missing");
        let early = format!("{cargo}\n{cargo}\ntest result: FAILED. 1 passed; 1 failed");
        assert!(!seen(&early, true).unwrap().is_all_of(whole), "it ended in other tests");
    }
}
