//! What a task was first asked for, when it was split or reissued.
//!
//! The planner that replaces a task writes the new descriptions, and it writes them short: on
//! 2026-12-22 every split cut some 2,000 characters down to 600. What fell out was never built, and
//! no audit missed it. So the agent and the audit of a replacing task read the first text as well.

use andaime_store::{Store, StoreError, TaskRow, TaskState};
use std::fmt::Write as _;

/// The most characters of the first description that are shown.
const ASKED_SHOWN: usize = 6_000;

/// The most tasks of one split that are named.
const PARTS_SHOWN: usize = 12;

/// The most replacements in a row that are followed for them.
const HOPS: usize = 8;

/// The section of a packet on what `task` was first asked for, without its heading. `None` for a
/// task that replaces no other, and for one that kept the whole text.
///
/// # Errors
/// The store could not be read.
pub(crate) async fn first_asked(store: &Store, task: &TaskRow) -> Result<Option<String>, StoreError> {
    let Some(replaced) = task.data.replaces.first() else { return Ok(None) };
    let root = task.data.lineage_root.as_ref().unwrap_or(replaced);
    let Some(first) = store.task(root).await?.filter(|t| t.run_id == task.run_id && t.id != task.id) else {
        return Ok(None);
    };
    let asked = first.data.description.trim();
    if asked.is_empty() || task.data.description.contains(asked) {
        return Ok(None);
    }
    // The other parts, from each split between the first task and this one.
    let mut others = Vec::new();
    let (mut part, mut from) = (task.id.clone(), Some(replaced.clone()));
    for _ in 0..HOPS {
        let Some(id) = from.take() else { break };
        let Some(split) = store.task(&id).await? else { break };
        for id in split.data.replaced_by.iter().filter(|id| **id != part).take(PARTS_SHOWN) {
            if let Some(other) = store.task(id).await?.filter(|t| t.state != TaskState::Replaced) {
                others.push(format!("{} ({})", other.id, other.title.trim()));
            }
        }
        from = split.data.replaces.first().cloned();
        part = split.id;
    }
    Ok(Some(section(&first, asked, &others)))
}

fn section(first: &TaskRow, asked: &str, others: &[String]) -> String {
    let mut s = format!(
        "This task was made from {} ({}). The description above sums up this task's part of it, and a summary loses \
         details: what the text below says about that part counts as well, except where the description above decides \
         otherwise.",
        first.id,
        first.title.trim()
    );
    if !others.is_empty() {
        let _ = write!(s, " Other tasks do the rest, leave it to them: {}.", others.join(", "));
    }
    let shown: String = asked.chars().take(ASKED_SHOWN).collect();
    let cut = if shown.len() < asked.len() { "\n\n(cut here)" } else { "" };
    let _ = write!(s, "\n\n{shown}{cut}");
    let proof = first.data.done_test.trim();
    if !proof.is_empty() {
        let _ = write!(s, "\n\nIts done-test was `{proof}`.");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testkit::Kit;
    use andaime_store::{BatchOptions, NewTask, TaskData};

    fn new(key: &str, description: &str) -> NewTask {
        NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: format!("The {key}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { description: description.into(), done_test: format!("test-{key}"), ..TaskData::default() },
        }
    }

    /// Adds `tasks` in place of `old`: their ids.
    async fn put(kit: &Kit, old: Option<&str>, tasks: Vec<NewTask>) -> Vec<String> {
        let options = BatchOptions { replaces: old.map(str::to_owned), marker: None };
        kit.ctx.store.add_tasks_with(kit.ctx.run_id, tasks, options).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_split_task_still_reads_what_was_first_asked_for() {
        let kit = Kit::new().await;
        let store = &kit.ctx.store;
        let row = async |id: &str| store.task(id).await.unwrap().unwrap();
        let first = put(&kit, None, vec![new("system", "Forty icons, every state, dark too.")]).await.remove(0);
        assert_eq!(first_asked(store, &row(&first).await).await.unwrap(), None, "it is the first");

        let parts = put(&kit, Some(&first), vec![new("fonts", "Set the fonts."), new("icons", "Draw icons.")]).await;
        let text = first_asked(store, &row(&parts[0]).await).await.unwrap().expect("it was cut from another");
        assert!(text.starts_with(&format!("This task was made from {first} (The system).")), "{text}");
        assert!(text.contains(&format!("leave it to them: {} (The icons).", parts[1])), "{text}");
        assert!(text.ends_with("Forty icons, every state, dark too.\n\nIts done-test was `test-system`."), "{text}");

        // Made again from a part: the first text still, not the summary it was made from.
        let again = put(&kit, Some(&parts[0]), vec![new("again", "Set the fonts well.")]).await.remove(0);
        let text = first_asked(store, &row(&again).await).await.unwrap().unwrap();
        assert!(text.contains("Forty icons") && text.contains(&format!("{} (The icons)", parts[1])), "{text}");
        assert!(!text.contains(&parts[0]), "the part it replaces is gone: {text}");

        let whole = "Set them.\n\nForty icons, every state, dark too.";
        let whole = put(&kit, Some(&again), vec![new("whole", whole)]).await.remove(0);
        assert_eq!(first_asked(store, &row(&whole).await).await.unwrap(), None, "nothing was lost");
    }

    #[tokio::test]
    async fn a_very_long_text_is_cut_and_says_so() {
        let kit = Kit::new().await;
        let id = put(&kit, None, vec![new("system", "x")]).await.remove(0);
        let mut first = kit.ctx.store.task(&id).await.unwrap().unwrap();
        first.data.done_test.clear();
        let text = section(&first, &"ä".repeat(ASKED_SHOWN + 1), &[]);
        assert!(text.ends_with("ä\n\n(cut here)"));
        assert_eq!(text.matches('ä').count(), ASKED_SHOWN);
    }
}
