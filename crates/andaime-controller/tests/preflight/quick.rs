//! What the controller sees in the commit itself, before any check runs.

use crate::link::shell_ok;
use crate::world::{World, check, gate, world, world_of};
use andaime_controller::run::{CacheMode, ControllerTool};
use andaime_store::TaskState;

/// Research documents land without the gate, in a group with others: what the quick checks find
/// must be told at `finish`, or it comes back after the whole group was checked.
#[tokio::test]
async fn research_documents_pass_the_quick_checks_before_they_wait_for_their_landing() {
    let settings = gate(true, false, 300, CacheMode::Off, None);
    let checks = vec![check("notes", "check notes", true), check("ci", "sh ci.sh", false)];
    let w = world_of("research", vec!["docs/**".into()], settings, checks, "").await;
    let blob = w.bare.git_with_input(&["hash-object", "-w", "--stdin"], "# Found\n");
    let docs = w.bare.git_with_input(&["mktree"], &format!("100644 blob {blob}\ta.md\n"));
    let top = format!("{}\n040000 tree {docs}\tdocs\n", w.bare.git(&["ls-tree", &w.main]));
    let tree = w.bare.git_with_input(&["mktree"], &top);
    let note = w.bare.git(&["commit-tree", &tree, "-p", &w.main, "-m", "note"]);
    w.bare.git(&["update-ref", "refs/heads/task/T-001", &note]);
    *w.link.commit.lock().unwrap() = (note.clone(), vec!["docs/a.md".into()]);

    w.link.set_command("check notes", shell_ok("docs/a.md: no sources\n[exit code: 1]", 1));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.60", &World::finish_args()).await;
    assert!(r.is_error && !r.end, "{}", r.content);
    assert!(r.content.contains("`notes` failed") && r.content.contains("docs/a.md: no sources"), "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.owner.as_deref()), (TaskState::Running, Some("builder-01")));
    assert_eq!(task.data.send_backs, 0);

    w.link.set_command("check notes", shell_ok("ok", 0));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.61", &World::finish_args()).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Gate);
    let waiting = w.store.research_waiting(w.ctx.run_id).await.unwrap();
    assert_eq!(waiting.iter().map(|(id, _)| id).collect::<Vec<_>>(), [&w.task]);
    assert!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().is_empty(), "it lands without the gate");
    assert_eq!(w.link.commands_at(&note), ["check notes", "check notes"], "only the quick check, once each time");
    assert_eq!(w.link.commands_at(&w.main), ["check notes"], "and once on main, to see whose failure it is");
}

/// `git show <commit>:<file> > <file>` leaves nothing when the commit has no such file. An agent
/// lost the test it had written that way, and called the task done.
#[tokio::test]
async fn a_file_the_commit_leaves_empty_is_told_once() {
    let w = world(gate(false, false, 300, CacheMode::Off, None), Vec::new(), "").await;
    let finish = async |sha: &str, call: &str| {
        *w.link.commit.lock().unwrap() = (sha.to_owned(), vec!["app.py".to_owned()]);
        w.tool().call(&w.ctx, &w.caller(), call, &World::finish_args()).await
    };
    // A file made empty on purpose, as `__init__.py` is, never had content.
    let written = w.bare.commit_file("task/T-001", &w.sha, "it's a test.py", "assert True\n");
    let marked = w.bare.commit_file("task/T-001", &written, "__init__.py", "");
    let emptied = w.bare.commit_file("task/T-001", &marked, "it's a test.py", "");
    let r = finish(&emptied, "builder-01.1.1.60").await;
    assert!(r.is_error && r.content.contains("they had content before: it's a test.py."), "{}", r.content);
    assert!(!r.content.contains("__init__.py"), "{}", r.content);
    let asked = r.content.lines().find(|l| l.starts_with("git show ")).unwrap();
    assert_eq!(asked, format!(r"git show '{emptied}~1:it'\''s a test.py' > 'it'\''s a test.py'"));
    assert_eq!(w.bare.git(&["show", &format!("{emptied}~1:it's a test.py")]), "assert True", "where it says");
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Running);

    let r = finish(&emptied, "builder-01.1.1.61").await;
    assert!(!r.is_error, "it is meant to be empty: {}", r.content);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Gate);
}

/// Each call of `finish` that names one reason more costs an agent another round of an hour.
#[tokio::test]
async fn all_that_is_wrong_with_the_work_is_told_in_one_answer() {
    let checks = vec![check("lint", "lint all", true)];
    let w = world(gate(true, false, 300, CacheMode::Off, None), checks, "").await;
    let written = w.bare.commit_file("task/T-001", &w.sha, "b.py", "assert True\n");
    let emptied = w.bare.commit_file("task/T-001", &written, "b.py", "");
    *w.link.commit.lock().unwrap() = (emptied, vec!["app.py".to_owned(), "b.py".to_owned()]);
    w.bare.commit_file("main", &w.main, "app.py", "print('c')\n");
    w.link.conflicts.lock().unwrap().push("app.py".into());
    let finish = async |call: &str| w.tool().call(&w.ctx, &w.caller(), call, &World::finish_args()).await;

    let r = finish("builder-01.1.1.65").await;
    assert!(r.is_error && !r.end, "{}", r.content);
    assert!(
        r.content.starts_with("Error: the task is not finished, for 2 reasons. See to all of them"),
        "{}",
        r.content
    );
    for part in [
        "\n\n1. Your commit leaves these files empty",
        "\n\n2. Main moved on while you worked, and both changed: app.py",
    ] {
        assert!(r.content.contains(part), "{part} is missing in: {}", r.content);
    }
    assert_eq!(w.link.commands_run(), Vec::<String>::new(), "it changes anyway: no check is spent on it");
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Running);

    w.link.conflicts.lock().unwrap().clear();
    let r = finish("builder-01.1.1.66").await;
    assert!(!r.is_error && r.end, "the file is meant to be empty: {}", r.content);
}

#[tokio::test]
async fn a_file_of_mains_left_empty_is_told_and_one_brought_back_is_not() {
    let w = world(gate(false, false, 300, CacheMode::Off, None), Vec::new(), "").await;
    let emptied = w.bare.commit_file("task/T-001", &w.sha, "app.py", "");
    let found = w.ctx.repos.emptied("demo", &w.main, &emptied).await.unwrap();
    assert_eq!(found, [("app.py".to_owned(), format!("{emptied}~1"))]);
    let back = w.bare.commit_file("task/T-001", &emptied, "app.py", "print('b')\n");
    assert!(w.ctx.repos.emptied("demo", &w.main, &back).await.unwrap().is_empty());
    assert!(w.ctx.repos.emptied("demo", &w.main, "HEAD").await.is_err());
}
