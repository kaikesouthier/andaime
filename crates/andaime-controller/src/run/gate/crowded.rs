//! A file that everybody changes is taken apart, and the machine sees to it itself.
//!
//! Tasks are done side by side and meet in the gate. Where two of them changed the same lines, one
//! goes back to its agent, who merges and has everything checked again, or it falls out of a batch and
//! waits for the next. One file that does this again and again holds too much. So the gate notes the
//! files of every such conflict, and one that was in [`FROM`] of them within a day becomes one task, which
//! moves what is in it into files of their own. No model is asked.
//!
//! Files that are nearly always in conflict together hold the same things in another form, as the words of
//! a page in three languages do: they are one task. Different files are taken apart side by side, up to
//! [`AT_ONCE`]. These tasks go before other work ([`crate::run::first`]): until they land, all others keep
//! meeting in these files.

use super::GateError;
use crate::git::MAIN;
use crate::run::done::is_done;
use crate::run::prove::add_task;
use crate::run::{Cluster, RunCtx, wait_while_paused};
use andaime_agent::Role;
use andaime_store::{NewTask, StoreError, TaskData, TaskRow, leases_overlap, now_ms};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::sync::Mutex;

/// How often it looks at what the gate noted.
const EVERY: Duration = Duration::from_secs(300);
/// So many conflicts within [`WITHIN_MS`] are the file's doing.
const FROM: usize = 4;
const WITHIN_MS: i64 = 24 * 3_600_000;
/// So long after a task for a file there is no other for it: work from before it still comes in.
const AGAIN_MS: i64 = 72 * 3_600_000;
/// Unless that did not help: the first task takes one area out, and in the last hours of this length, all of them after
/// it, the file was in so many conflicts.
const SOON_MS: i64 = 8 * 3_600_000;
const AS_OFTEN: usize = 8;
/// A task that is in conflict in a file again within this long says nothing new about the file: it fell
/// out of one batch after another, or went back for what it fell out for.
const SAME_MS: i64 = 3_600_000;
/// So many of its tasks are open at once: each is a large move, and in conflict with much.
const AT_ONCE: usize = 3;
/// Who made its tasks.
pub(crate) const FOR_FILES: &str = "crowded";

/// What is known of one file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Crowd {
    /// When it was in conflict, and with whose work.
    clashes: Vec<(i64, String)>,
    /// When the last task for it was made.
    asked: i64,
}

impl Crowd {
    /// Whether there may be a task for it at `now`, as far as the last one goes.
    ///
    /// Seen live: one file was in thirty conflicts in the half day after its first area was out.
    fn again(&self, now: i64) -> bool {
        let since = now.saturating_sub(self.asked);
        let lately = || self.clashes.iter().filter(|(at, _)| now.saturating_sub(*at) < SOON_MS).count();
        self.asked == 0 || since >= AGAIN_MS || (since >= SOON_MS && lately() >= AS_OFTEN)
    }

    /// Whether it is in conflict whenever `other` is, and the other way round, but for one time in five.
    fn goes_with(&self, other: &Self) -> bool {
        let same = |(at, task): &&(i64, String)| {
            other.clashes.iter().any(|(then, who)| who == task && then.abs_diff(*at) < SAME_MS.unsigned_abs())
        };
        let shared = self.clashes.iter().filter(same).count();
        shared * 5 >= self.clashes.len().max(other.clashes.len()) * 4
    }
}

type Book = BTreeMap<String, Crowd>;

/// The gate notes conflicts while a task is made.
static WRITES: Mutex<()> = Mutex::const_new(());

fn book_key(ctx: &RunCtx) -> String {
    format!("crowded.{}", ctx.settings.project)
}

/// Changes the book, without what is too old to matter at `now`, and stores it if that changed
/// anything.
async fn change<T>(ctx: &RunCtx, now: i64, with: impl FnOnce(&mut Book) -> T) -> Result<T, StoreError> {
    let _one = WRITES.lock().await;
    let text = ctx.store.meta(&book_key(ctx)).await?;
    let mut book: Book = text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let before = book.clone();
    for crowd in book.values_mut() {
        crowd.clashes.retain(|(at, _)| now.saturating_sub(*at) < WITHIN_MS);
    }
    book.retain(|_, crowd| !crowd.clashes.is_empty() || now.saturating_sub(crowd.asked) < AGAIN_MS);
    let out = with(&mut book);
    if book != before {
        let text = serde_json::to_string(&book).map_err(|_| StoreError::Encode("which files are in conflict"))?;
        ctx.store.set_meta(&book_key(ctx), &text).await?;
    }
    Ok(out)
}

/// Notes that the work of `task` went back, or fell out of a batch, for a conflict in `files`.
pub(super) async fn note(ctx: &RunCtx, task: &str, files: &[String], now: i64) {
    let noted = change(ctx, now, |book| {
        for file in files.iter().collect::<BTreeSet<_>>() {
            let clashes = &mut book.entry(file.clone()).or_default().clashes;
            if !clashes.iter().any(|(at, who)| who == task && now.saturating_sub(*at) < SAME_MS) {
                clashes.push((now, task.to_owned()));
            }
        }
    });
    if let Err(error) = noted.await {
        tracing::warn!(%task, %error, "could not note which files are in conflict");
    }
}

/// Has crowded files taken apart, until the run ends.
pub async fn run_splitter(ctx: RunCtx) {
    let mut events = ctx.events.subscribe();
    loop {
        if is_done(&ctx).await || !wait_while_paused(&ctx, &mut events).await {
            return;
        }
        if let Err(error) = go(&ctx, now_ms()).await {
            tracing::warn!(%error, "could not see to the files that are often in conflict");
        }
        tokio::select! {
            () = ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(EVERY) => {}
        }
    }
}

/// Makes a task for each file that is in too many conflicts, and what goes with it, those with the most
/// first, while there is room for one more.
async fn go(ctx: &RunCtx, now: i64) -> Result<(), GateError> {
    let mut open: Vec<Vec<String>> = ctx.store.open_tasks(ctx.run_id).await?.into_iter().filter_map(of_it).collect();
    if open.len() >= AT_ONCE {
        return Ok(());
    }
    let mut crowded: Vec<(String, Crowd)> = change(ctx, now, |book| {
        let many = |(_, crowd): &(&String, &Crowd)| crowd.clashes.len() >= FROM;
        book.iter().filter(many).map(|(file, crowd)| (file.clone(), crowd.clone())).collect()
    })
    .await?;
    if crowded.is_empty() {
        return Ok(());
    }
    // One that is gone from main meanwhile crowds nobody.
    let project = &ctx.settings.project;
    let Some(main) = ctx.repos.rev(project, MAIN).await? else { return Ok(()) };
    let names: Vec<String> = crowded.iter().map(|(file, _)| file.clone()).collect();
    let there = ctx.repos.present(project, &main, &names).await?;
    crowded.retain(|(file, _)| there.contains(file));
    let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
    let Some(cluster) = ctx.settings.clusters.iter().find(builds) else { return Ok(()) };
    for mut group in groups(crowded) {
        // While one of them is taken apart, the others wait to see how: all are cut the same way.
        let places = |group: &[(String, Crowd)]| group.iter().flat_map(|(file, _)| places(file)).collect::<Vec<_>>();
        if open.len() >= AT_ONCE || open.iter().any(|held| leases_overlap(held, &places(&group))) {
            continue;
        }
        group.retain(|(_, crowd)| crowd.again(now));
        let places = places(&group);
        let Some((_, crowd)) = group.first() else { continue };
        let crowd = crowd.clone();
        let files: Vec<String> = group.into_iter().map(|(file, _)| file).collect();
        let task = NewTask {
            key: "split".into(),
            cluster: cluster.id.clone(),
            title: format!("Take {} apart: work done side by side keeps meeting in {}", named(&files), it(&files)),
            kind: "build".into(),
            priority: "high".into(),
            deps: Vec::new(),
            data: TaskData {
                description: told(&files, &crowd),
                files: places.clone(),
                lease_mode: ctx.settings.lease_policy.mode(),
                created_by: FOR_FILES.into(),
                ..TaskData::default()
            },
        };
        if add_task(ctx, task).await? {
            open.push(places);
            change(ctx, now, |book| {
                for file in files {
                    book.entry(file).or_default().asked = now;
                }
            })
            .await?;
        }
    }
    Ok(())
}

/// The files of `task`, if it takes some apart.
fn of_it(task: TaskRow) -> Option<Vec<String>> {
    (task.data.created_by == FOR_FILES).then_some(task.data.files)
}

/// The files that are one task each time, the most crowded first.
fn groups(mut crowded: Vec<(String, Crowd)>) -> Vec<Vec<(String, Crowd)>> {
    crowded.sort_by_key(|(_, crowd)| std::cmp::Reverse(crowd.clashes.len()));
    let mut groups: Vec<Vec<(String, Crowd)>> = Vec::new();
    for (file, crowd) in crowded {
        let with = |group: &&mut Vec<(String, Crowd)>| group.first().is_some_and(|(_, first)| first.goes_with(&crowd));
        match groups.iter_mut().find(with) {
            Some(group) => group.push((file, crowd)),
            None => groups.push(vec![(file, crowd)]),
        }
    }
    groups
}

/// The names of `files` in a title.
fn named(files: &[String]) -> String {
    match files {
        [one] => one.clone(),
        [one, two] => format!("{one} and {two}"),
        [one, two, three] => format!("{one}, {two} and {three}"),
        [one, two, more @ ..] => format!("{one}, {two} and {} more", more.len()),
        [] => String::new(),
    }
}

/// What stands for `files` after they were named.
fn it(files: &[String]) -> &'static str {
    if files.len() == 1 { "it" } else { "them" }
}

/// The file, and what is named after it beside it, where its parts may go. The task may ask for more.
fn places(file: &str) -> Vec<String> {
    let exact: String = file.chars().map(|c| if "[]{}*?\\".contains(c) { '?' } else { c }).collect();
    let (folder, name) = exact.rsplit_once('/').map_or(("", exact.as_str()), |(folder, name)| (folder, name));
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let beside = |what: &str| if folder.is_empty() { what.to_owned() } else { format!("{folder}/{what}") };
    if stem.is_empty() {
        return vec![exact];
    }
    vec![beside(&format!("{stem}*")), beside(&format!("{stem}*/**")), exact]
}

/// The task for crowded files; `crowd`: what is known of the first of them.
fn told(files: &[String], crowd: &Crowd) -> String {
    let who: BTreeSet<&str> = crowd.clashes.iter().map(|(_, task)| task.as_str()).collect();
    let quoted: Vec<String> = files.iter().map(|file| format!("`{file}`")).collect();
    let (all, first) = (quoted.join(", "), quoted.first().map_or("", String::as_str));
    let together = if files.len() == 1 {
        String::new()
    } else {
        format!(
            "\n\nThese files are nearly always in conflict together: {all}. So they hold the same things, each in its own \
             form. What is said here of {first} goes for all of them. Cut them all the same way, and take an area out of \
             all of them at once, so that who changes this area finds its part of each under the same name."
        )
    };
    let before = if crowd.asked == 0 {
        ""
    } else {
        "\n\nAn area was taken out of it before (`git log` shows it), and that was not enough: what the tasks above change \
         is still in it."
    };
    format!(
        "In the last 24 hours {first} was in {} of the conflicts between finished changes in the merge gate (with {}). \
         Each of them cost an agent a merge and a whole new round of checks, or a change its turn to land. The file holds \
         things that have nothing to do with each other, so people who work on different things meet in it.{before}{together}\n\n\
         Move what is in it into files of their own, one for each area, so that the next change of one area touches no \
         other. Look first at what the tasks above changed in it (`git log` with the file's name): the parts that \
         different tasks change are the areas that have to come apart, not equal lengths. Where every task adds a line \
         to one long list in it, such as a table of routes or of names, let each area keep its own list, and have the \
         file put them together.\n\n\
         What the program does stays exactly as it is: move code, and change nothing in it. No new behaviour, no \
         renaming, no clearing up on the way, and every test passes unchanged.\n\n\
         Others work on this file while you do, and a large move is in conflict with all of them. So:\n\n\
         1. Take the area first that others change most, and hand in as soon as that one stands by itself. A small move \
         that is on main today helps more than a whole one that never gets there. More areas may follow before you hand \
         in only if they are as quickly done.\n\
         2. Merge main right before you hand in. What others changed meanwhile in the code you moved goes along to its \
         new place.\n\
         3. Keep the old names in {first} as thin forwards to the new places, so that work begun before yours still \
         fits. Take a forward away only when nothing uses it any more.\n\n\
         If the file is not written by hand but made by a tool, do not take it apart. See to it that nobody has to merge \
         it: it is made again from its sources, or not kept in the repository at all.\n\n\
         Say in your report which areas are out, which are still in the file, and where new code of each belongs.",
        crowd.clashes.len(),
        who.into_iter().collect::<Vec<_>>().join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testkit::Kit;
    use andaime_store::TaskState;

    const HOUR: i64 = 3_600_000;
    const NOW: i64 = 1_797_552_000_000;

    async fn kit() -> Kit {
        let kit = Kit::new().await;
        kit.ctx.repos.init("demo").await.unwrap();
        let mut main = None;
        for file in ["server.py", "routes.py", "styles.css", "words_en.json", "words_es.json", "words_pt.json"] {
            main = kit.ctx.repos.put_file("demo", main.as_deref(), (file, "code"), "x").await.unwrap();
        }
        kit
    }

    async fn clash(kit: &Kit, task: &str, files: &[&str], at: i64) {
        note(&kit.ctx, task, &files.iter().map(|f| (*f).to_owned()).collect::<Vec<_>>(), at).await;
    }

    async fn tasks(kit: &Kit) -> Vec<TaskRow> {
        let mut tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        tasks.retain(|t| t.data.created_by == FOR_FILES);
        tasks
    }

    #[tokio::test]
    async fn a_file_that_is_in_many_conflicts_of_a_day_becomes_one_task() {
        let kit = kit().await;
        clash(&kit, "T-001", &["server.py", "server.py", "gone.py"], NOW - 25 * HOUR).await;
        for (task, ago) in [("T-002", 2 * HOUR), ("T-003", HOUR), ("T-002", 0)] {
            clash(&kit, task, &["server.py", "gone.py"], NOW - ago).await;
        }
        for ago in [3, 2, 1] {
            clash(&kit, "T-003", &["server.py"], NOW - ago * HOUR / 4).await;
        }
        go(&kit.ctx, NOW).await.unwrap();
        assert!(
            tasks(&kit).await.is_empty(),
            "three in a day: the first was before that, and T-003 fell out of one batch after another"
        );

        clash(&kit, "T-004", &["server.py", "gone.py"], NOW).await;
        clash(&kit, "T-004", &["gone.py"], NOW).await;
        go(&kit.ctx, NOW).await.unwrap();
        go(&kit.ctx, NOW).await.unwrap();
        let made = tasks(&kit).await;
        assert_eq!(made.len(), 1, "{made:?}");
        assert_eq!(made[0].title, "Take server.py apart: work done side by side keeps meeting in it");
        assert_eq!(made[0].data.files, ["server*", "server*/**", "server.py"]);
        let says = &made[0].data.description;
        for what in ["in 4 of the conflicts", "(with T-002, T-003, T-004)", "thin forwards", "hand in as soon as"] {
            assert!(says.contains(what), "{what}: {says}");
        }
    }

    #[test]
    fn its_parts_go_beside_it_whatever_it_is_called() {
        assert_eq!(places("core/server.py"), ["core/server*", "core/server*/**", "core/server.py"]);
        assert_eq!(places("app/[id]/page.test.tsx"), ["app/?id?/page*", "app/?id?/page*/**", "app/?id?/page.test.tsx"]);
        assert_eq!(places("Makefile"), ["Makefile*", "Makefile*/**", "Makefile"]);
        assert_eq!(places("etc/.env.example"), ["etc/.env.example"]);
        for place in places("app/[id]/{a}*?.ts") {
            assert!(andaime_store::valid_entry("files", &place).is_ok(), "{place}");
        }
    }

    /// `times` conflicts of different tasks in `files`, at `at`.
    async fn crowd(kit: &Kit, files: &[&str], times: usize, at: i64) {
        for n in 0..times {
            clash(kit, &format!("T-1{n:02}"), files, at).await;
        }
    }

    #[tokio::test]
    async fn there_are_few_such_tasks_at_once_and_none_for_the_same_file_within_three_days() {
        let kit = kit().await;
        crowd(&kit, &["server.py"], FROM + 3, NOW).await;
        crowd(&kit, &["routes.py"], FROM + 2, NOW + 2 * HOUR).await;
        crowd(&kit, &["styles.css"], FROM + 1, NOW + 4 * HOUR).await;
        crowd(&kit, &["words_en.json"], FROM, NOW + 6 * HOUR).await;
        go(&kit.ctx, NOW + 6 * HOUR).await.unwrap();
        go(&kit.ctx, NOW + 6 * HOUR).await.unwrap();
        let first = tasks(&kit).await;
        let of = |tasks: &[TaskRow]| tasks.iter().map(|t| t.data.files[2].clone()).collect::<Vec<_>>();
        assert_eq!(of(&first), ["server.py", "routes.py", "styles.css"], "the fourth waits");
        assert!(first.iter().all(crate::run::first::urgent), "others keep meeting in it until it landed");

        kit.ctx.store.set_task_state(&first[0].id, TaskState::Merged, None).await.unwrap();
        go(&kit.ctx, NOW + 6 * HOUR).await.unwrap();
        assert_eq!(of(&tasks(&kit).await), ["server.py", "routes.py", "styles.css", "words_en.json"]);
        for task in tasks(&kit).await {
            kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
        }

        crowd(&kit, &["server.py"], FROM, NOW + 71 * HOUR).await;
        go(&kit.ctx, NOW + 71 * HOUR).await.unwrap();
        assert_eq!(tasks(&kit).await.len(), 4, "it was taken apart less than three days ago");
        go(&kit.ctx, NOW + 79 * HOUR).await.unwrap();
        assert_eq!(tasks(&kit).await.len(), 5);
    }

    #[tokio::test]
    async fn a_file_that_is_crowded_as_before_is_taken_apart_again_the_same_day() {
        let kit = kit().await;
        crowd(&kit, &["server.py"], FROM, NOW).await;
        go(&kit.ctx, NOW).await.unwrap();
        let first = tasks(&kit).await.remove(0);
        assert!(!first.data.description.contains("was taken out of it before"), "{}", first.data.description);
        kit.ctx.store.set_task_state(&first.id, TaskState::Merged, None).await.unwrap();

        crowd(&kit, &["server.py"], AS_OFTEN - 1, NOW + 6 * HOUR).await;
        go(&kit.ctx, NOW + 9 * HOUR).await.unwrap();
        assert_eq!(tasks(&kit).await.len(), 1, "it is in fewer conflicts now");
        clash(&kit, "T-040", &["server.py"], NOW + 7 * HOUR).await;
        go(&kit.ctx, NOW + 7 * HOUR).await.unwrap();
        assert_eq!(tasks(&kit).await.len(), 1, "some of them may be from before");
        go(&kit.ctx, NOW + 9 * HOUR).await.unwrap();
        let made = tasks(&kit).await;
        assert_eq!(made.len(), 2);
        assert!(made[1].data.description.contains("was taken out of it before"), "{}", made[1].data.description);
    }

    #[tokio::test]
    async fn files_that_are_always_in_conflict_together_are_one_task_beside_that_of_another_file() {
        let kit = kit().await;
        let words = ["words_en.json", "words_es.json", "words_pt.json"];
        crowd(&kit, &words, FROM, NOW).await;
        // Once in five it is two of them only, and once it is all of them with the other file.
        clash(&kit, "T-020", &words[..2], NOW).await;
        clash(&kit, "T-021", &[words[0], words[1], words[2], "server.py"], NOW + HOUR).await;
        crowd(&kit, &["server.py"], FROM, NOW + 2 * HOUR).await;
        go(&kit.ctx, NOW + 2 * HOUR).await.unwrap();
        go(&kit.ctx, NOW + 2 * HOUR).await.unwrap();
        let made = tasks(&kit).await;
        let titles: Vec<&str> = made.iter().map(|t| t.title.split(':').next().unwrap()).collect();
        assert_eq!(titles, ["Take words_en.json, words_es.json and words_pt.json apart", "Take server.py apart"]);
        assert_eq!(made[0].data.files.len(), 9, "{:?}", made[0].data.files);
        assert!(words.iter().all(|w| made[0].data.files.iter().any(|f| f == w)));
        let says = &made[0].data.description;
        assert!(
            says.contains("always in conflict together: `words_en.json`, `words_es.json`, `words_pt.json`"),
            "{says}"
        );
        assert!(!made[1].data.description.contains("together:"), "{}", made[1].data.description);
    }

    #[tokio::test]
    async fn while_one_of_them_is_taken_apart_the_others_wait_to_see_how() {
        let kit = kit().await;
        crowd(&kit, &["words_en.json"], FROM, NOW).await;
        go(&kit.ctx, NOW).await.unwrap();
        crowd(&kit, &["words_en.json", "words_es.json", "words_pt.json"], FROM + 16, NOW + 2 * HOUR).await;
        go(&kit.ctx, NOW + 2 * HOUR).await.unwrap();
        let first = tasks(&kit).await;
        assert_eq!(first.len(), 1, "it was the only one that was crowded: {first:?}");

        kit.ctx.store.set_task_state(&first[0].id, TaskState::Merged, None).await.unwrap();
        go(&kit.ctx, NOW + 2 * HOUR).await.unwrap();
        let made = tasks(&kit).await;
        assert_eq!(made.len(), 2);
        assert_eq!(
            made[1].title,
            "Take words_es.json and words_pt.json apart: work done side by side keeps meeting in them"
        );
    }
}
