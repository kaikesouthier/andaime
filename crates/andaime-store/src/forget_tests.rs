use super::*;
use crate::testing::store;
use crate::{NewAgent, NewTask};
use rusqlite::types::Value;

/// A column: its name, its type, and whether a row has to say something for it.
type Column = (String, String, bool);

/// Every table with a column that says whose a row is, and its columns.
fn owned_tables(c: &Connection) -> Vec<(String, Vec<Column>)> {
    let names: Vec<String> = c
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND sql LIKE 'CREATE TABLE%'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let columns = |table: &str| {
        c.prepare(&format!("SELECT name, type, \"notnull\" AND dflt_value IS NULL FROM pragma_table_info('{table}')"))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<Column>>()
    };
    let whose = ["run_id", "agent_id", "task_id", "project", "project_id", "batch_id"];
    names
        .into_iter()
        .map(|name| (columns(&name), name))
        // The log of who did what stays, and so does the list of what was deleted.
        .filter(|(_, name)| !["audit_log", "deleted_projects", "sqlite_sequence"].contains(&name.as_str()))
        .filter(|(columns, _)| columns.iter().any(|(column, ..)| whose.contains(&column.as_str())))
        .map(|(columns, name)| (name, columns))
        .collect()
}

/// One row of `project` in every such table, `n` in all its numbers.
fn fill(c: &Connection, project: &str, n: i64) {
    c.pragma_update(None, "defer_foreign_keys", true).unwrap();
    for (table, columns) in owned_tables(c) {
        let row: Vec<(&str, Value)> = columns
            .iter()
            .filter_map(|(column, kind, needed)| {
                let text = |s: String| Some((column.as_str(), Value::Text(s)));
                match (column.as_str(), kind.as_str()) {
                    ("project" | "project_id", _) => text(project.into()),
                    ("agent_id" | "requested_by", _) => text(format!("{project}_builder-01")),
                    ("task_id" | "task" | "depends_on", _) => text(format!("T-{n}")),
                    ("run_id", _) => Some(("run_id", Value::Integer(n))),
                    ("worker_id", _) => text("w-01".into()),
                    ("user_id" | "created_by" | "invited_by", _) => text("u-1".into()),
                    ("id", "TEXT") => text(match table.as_str() {
                        "agents" => format!("{project}_builder-01"),
                        "tasks" => format!("T-{n}"),
                        _ => format!("{project}-{n}"),
                    }),
                    (_, "TEXT") if *needed => text(format!("{project}-{n}")),
                    (_, "INTEGER") if *needed || column == "id" => Some((column.as_str(), Value::Integer(n))),
                    _ => None,
                }
            })
            .collect();
        let names: Vec<&str> = row.iter().map(|(name, _)| *name).collect();
        let marks = vec!["?"; names.len()].join(", ");
        c.execute(
            &format!("INSERT INTO {table} ({}) VALUES ({marks})", names.join(", ")),
            rusqlite::params_from_iter(row.iter().map(|(_, value)| value)),
        )
        .unwrap_or_else(|e| panic!("{table}: {e}"));
    }
}

fn meta_of(project: &str, n: i64) -> Vec<String> {
    let mut keys: Vec<String> = META_BY_PROJECT.iter().map(|k| format!("{k}.{project}")).collect();
    keys.extend(META_IN_PROJECT.iter().map(|k| format!("{k}.{project}.A1")));
    keys.extend(META_BY_RUN.iter().flat_map(|k| [format!("{k}.{n}"), format!("{k}.{n}.A1")]));
    keys.extend(META_BY_AGENT.iter().map(|k| format!("{k}.{project}_builder-01.3")));
    keys.extend(META_BY_TASK.iter().map(|k| format!("{k}.T-{n}")));
    keys.push(format!("gate_progress.{n}"));
    keys
}

/// How many rows of a project each table has, found by any cell that names it.
fn traces(c: &Connection, project: &str, n: i64) -> Vec<(String, usize)> {
    let (agent, task) = (format!("{project}_builder-01"), format!("T-{n}"));
    owned_tables(c)
        .into_iter()
        .map(|(table, _)| {
            let mut st = c.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let names: Vec<String> = st.column_names().map(str::to_owned).collect();
            let ours = |r: &rusqlite::Row<'_>| {
                Ok(names.iter().enumerate().any(|(i, name)| match r.get::<_, Value>(i).unwrap() {
                    Value::Text(t) => t == project || t == agent || t == task,
                    Value::Integer(run) => name == "run_id" && run == n,
                    _ => false,
                }))
            };
            let rows = st.query_map([], ours).unwrap().filter(|r| *r.as_ref().unwrap()).count();
            (table, rows)
        })
        .collect()
}

async fn two_projects() -> (tempfile::TempDir, Store) {
    let (dir, s) = store().await;
    s.db.write(|c| {
            c.execute_batch(
                "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at)
                     VALUES ('w-01', 1, 'a', 'fp', 't', 1);
                 INSERT INTO users (id, username, display_name, global_role, status, created_at, updated_at)
                     VALUES ('u-1', 'one', 'One', 'member', 'active', 1, 1);",
            )
            .ctx("a worker and a user")?;
            for (project, n) in [("gone", 40), ("stays", 41)] {
                c.execute(
                    "INSERT INTO projects (id, name, created_at, updated_at, agent_prefix) VALUES (?1, ?1, 1, 1, ?1 || '_')",
                    [project],
                )
                .ctx("a project")?;
                fill(c, project, n);
                for key in meta_of(project, n) {
                    c.execute("INSERT INTO meta (key, value) VALUES (?1, 'x')", [key]).ctx("a note")?;
                }
            }
            Ok(())
        })
        .await
        .unwrap();
    (dir, s)
}

async fn rows(s: &Store, project: &'static str, n: i64) -> Vec<(String, usize)> {
    s.db.write(move |c| Ok(traces(c, project, n))).await.unwrap()
}

/// Not only the rows: the words are in none of the store's files any more.
#[tokio::test]
async fn the_words_of_a_deleted_project_are_in_no_file() {
    let (dir, s) = two_projects().await;
    let words = |of: &str| {
        let files = std::fs::read_dir(dir.path()).unwrap().map(|file| std::fs::read(file.unwrap().path()).unwrap());
        files.filter(|bytes| bytes.windows(of.len()).any(|w| w == of.as_bytes())).count()
    };
    s.db.write(|c| {
        c.execute("UPDATE agent_messages SET message = 'zimtquark ' || message WHERE agent_id = 'gone_builder-01'", [])
            .ctx("say a word")
            .map(drop)
    })
    .await
    .unwrap();
    assert!(words("zimtquark") > 0);
    s.update_project_state("gone", ProjectState::Archived).await.unwrap();
    s.delete_project("gone").await.unwrap().unwrap();
    let deleted = s.deleted_projects().await.unwrap().remove(0);
    s.clear_deleted(&deleted).await.unwrap();
    for _ in 0..100 {
        if words("zimtquark") == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(words("zimtquark"), 0);
    assert!(words("stays_builder-01") > 0, "the other project is whole");
}

/// A project's usage-by-key rows go with the project's other rows.
#[tokio::test]
async fn a_deleted_project_takes_its_usage_by_key_rows_with_it() {
    let (_dir, s) = two_projects().await;
    assert_eq!(s.usage_by_key_on("gone-40").await.unwrap().len(), 1);
    assert_eq!(s.usage_by_key_on("stays-41").await.unwrap().len(), 1);
    s.update_project_state("gone", ProjectState::Archived).await.unwrap();
    s.delete_project("gone").await.unwrap().unwrap();
    assert!(s.usage_by_key_on("gone-40").await.unwrap().is_empty(), "the deleted project's rows are gone");
    assert_eq!(s.usage_by_key_on("stays-41").await.unwrap().len(), 1, "the other project's rows stay");
}

#[tokio::test]
async fn a_deleted_project_leaves_nothing_and_the_others_lose_nothing() {
    let (_dir, s) = two_projects().await;
    let kept = rows(&s, "stays", 41).await;
    assert!(kept.iter().all(|(_, n)| *n == 1), "the test has a row in every table that has an owner: {kept:?}");
    assert_eq!(rows(&s, "gone", 40).await, kept);

    let refused = s.delete_project("gone").await.unwrap_err();
    assert!(refused.to_string().contains("only an archived project"), "{refused}");
    assert_eq!(s.delete_project("nobody").await.unwrap(), None);
    s.update_project_state("gone", ProjectState::Archived).await.unwrap();
    let id = s.delete_project("gone").await.unwrap().unwrap();
    assert_eq!(s.project("gone").await.unwrap(), None);
    assert_eq!(s.open_run("gone").await.unwrap(), None, "a new project of that name begins anew");
    let deleted = s.deleted_projects().await.unwrap().remove(0);
    assert_eq!((deleted.id, deleted.runs.as_slice()), (id, &[40][..]));

    s.clear_deleted(&deleted).await.unwrap();
    let left: Vec<_> = rows(&s, "gone", 40).await.into_iter().filter(|(_, n)| *n > 0).collect();
    assert_eq!(left, [], "nothing names it");
    assert_eq!(s.run_by_id(40).await.unwrap(), None);
    assert_eq!(rows(&s, "stays", 41).await, kept);
    let notes: Vec<String> = s.meta_with_prefix("").await.unwrap().into_iter().map(|(key, _)| key).collect();
    let mut others = meta_of("stays", 41);
    others.sort();
    assert_eq!(notes.into_iter().filter(|k| !k.starts_with("schema")).collect::<Vec<_>>(), others);

    let cleared = s.deleted_projects().await.unwrap().remove(0);
    assert_eq!((cleared.runs.len(), cleared.workers.len()), (0, 0));
    s.clear_deleted(&cleared).await.unwrap();
    for worker in ["w-01", "w-02", "w-01"] {
        s.note_deleted_on(id, worker).await.unwrap();
    }
    assert_eq!(s.deleted_projects().await.unwrap()[0].workers, ["w-01", "w-02"]);
}

/// A worker that was away has the folders of `builder-01` and its `T-001` still: a new agent and a new
/// task by those names would find them.
#[tokio::test]
async fn the_names_and_numbers_of_a_deleted_project_are_never_given_out_again() {
    let (_dir, s) = store().await;
    let start = async |project: &str| {
        let run = s.current_run(project).await.unwrap().id;
        let prefix = s.agent_prefix(project).await.unwrap();
        let agent =
            NewAgent { id: format!("{prefix}builder-01"), run_id: run, cluster: "c".into(), role: "builder".into() };
        s.ensure_configured_agent(agent).await.unwrap();
        let task = NewTask { title: "one".into(), cluster: "c".into(), ..NewTask::default() };
        (prefix, s.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0))
    };
    assert_eq!(start("first").await, (String::new(), "T-001".into()));
    assert_eq!(start("shop").await, ("shop_".into(), "T-002".into()));
    for project in ["shop", "first"] {
        s.update_project_state(project, ProjectState::Archived).await.unwrap();
        s.delete_project(project).await.unwrap().unwrap();
    }
    for deleted in s.deleted_projects().await.unwrap() {
        s.clear_deleted(&deleted).await.unwrap();
    }
    assert_eq!(start("shop").await, ("shop-2_".into(), "T-003".into()));
    assert_eq!(start("first").await, ("first_".into(), "T-004".into()), "nobody gets the plain names again");
}
