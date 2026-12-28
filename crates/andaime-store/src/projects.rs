//! The project registry: one row per project the controller knows, including the legacy project
//! that existing runs already name in `runs.project`.

use crate::query::{query_all, query_one, query_value};
use crate::{ProjectState, Sql, Store, StoreError, now_ms};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

/// A registered project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRow {
    pub id: String,
    pub name: String,
    pub description: String,
    /// The project's configuration, kept as the controller supplies it (JSON text).
    pub config: String,
    pub state: ProjectState,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived_at: Option<i64>,
    /// The owner started it and did not stop it: it runs again after a restart of the controller.
    pub wanted: bool,
}

/// A project to create or upsert.
#[derive(Clone, Debug)]
pub struct NewProject<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    pub config: &'a str,
}

const PROJECT_COLS: &str = "id, name, description, config, state, created_at, updated_at, archived_at, wanted";

/// What stands between a project and the name of an agent of it. No plain agent name has one and a
/// prefix ends with its only one, so a name says in one way which project it is of. Exec ids keep
/// `.` between their own parts.
pub const PROJECT_SEPARATOR: char = '_';
/// The most characters of a project's id in the names of its agents. An agent's name is part of its
/// container's, its folders' and its calls' ids, and may be 64 characters long.
const PREFIX_CHARS: usize = 32;

/// What goes before the names of `project`'s agents, on the `n`th try: its id, with nothing in it
/// but what a name may have and [`PROJECT_SEPARATOR`] nowhere but at the end.
fn agent_prefix(project: &str, n: u32) -> String {
    let id: String = project
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_lowercase() } else { '-' })
        .take(PREFIX_CHARS)
        .collect();
    let id = if id.starts_with(|c: char| c.is_ascii_alphanumeric()) { id } else { format!("p{id}") };
    let nth = if n < 2 { String::new() } else { format!("-{n}") };
    format!("{id}{nth}{PROJECT_SEPARATOR}")
}

/// Whether it is settled which project's agents have plain names. Once a deleted one's had them, no
/// other gets them.
fn plainly_named(c: &Connection) -> Result<bool, StoreError> {
    query_value(
        c,
        "SELECT EXISTS (SELECT 1 FROM projects WHERE agent_prefix = '')
             OR EXISTS (SELECT 1 FROM deleted_projects WHERE agent_prefix = '')",
        [],
        |r| r.get(0),
        "read which project has plain names",
    )
}

/// Whether `project` may have the plain names nobody has yet: it has agents, from before names said
/// whose they are, or no project has.
fn may_be_plain(c: &Connection, project: &str) -> Result<bool, StoreError> {
    query_value(
        c,
        "SELECT NOT EXISTS (SELECT 1 FROM agents)
             OR EXISTS (SELECT 1 FROM agents a JOIN runs r ON r.id = a.run_id WHERE r.project = ?1)",
        [project],
        |r| r.get(0),
        "read whose the plain names are",
    )
}

fn project_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectRow> {
    Ok(ProjectRow {
        id: r.get(0)?,
        name: r.get(1)?,
        description: r.get(2)?,
        config: r.get(3)?,
        state: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
        archived_at: r.get(7)?,
        wanted: r.get(8)?,
    })
}

fn read_project(c: &Connection, id: &str, what: &'static str) -> Result<Option<ProjectRow>, StoreError> {
    query_one(c, &format!("SELECT {PROJECT_COLS} FROM projects WHERE id = ?1"), [id], project_from_row, what)
}

impl Store {
    /// Registers a project if it is not registered yet and returns its row. Existing projects keep
    /// their name, config and state. This is the on-demand mapping whose id is a `runs.project`
    /// value or a configured project id.
    ///
    /// # Errors
    /// The write failed or the row could not be read back.
    pub async fn ensure_project(&self, id: &str, name: &str) -> Result<ProjectRow, StoreError> {
        let (id, name) = (id.to_owned(), name.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "INSERT OR IGNORE INTO projects (id, name, description, config, state, created_at, updated_at)
                     VALUES (?1, ?2, '', '{}', 'active', ?3, ?3)",
                    params![id, name, now],
                )
                .ctx("ensure a project")?;
                query_value(
                    c,
                    &format!("SELECT {PROJECT_COLS} FROM projects WHERE id = ?1"),
                    [&id],
                    project_from_row,
                    "read an ensured project",
                )
            })
            .await
    }

    /// Inserts a project or updates its display name, description and config. The lifecycle state
    /// and creation time are kept on update; use [`Store::update_project_state`] for the state.
    ///
    /// # Errors
    /// The write failed or the row could not be read back.
    pub async fn upsert_project(&self, new: NewProject<'_>) -> Result<ProjectRow, StoreError> {
        let (id, name, description, config) =
            (new.id.to_owned(), new.name.to_owned(), new.description.to_owned(), new.config.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "INSERT INTO projects (id, name, description, config, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?5)
                     ON CONFLICT (id) DO UPDATE SET
                         name = excluded.name,
                         description = excluded.description,
                         config = excluded.config,
                         updated_at = excluded.updated_at",
                    params![id, name, description, config, now],
                )
                .ctx("upsert a project")?;
                query_value(
                    c,
                    &format!("SELECT {PROJECT_COLS} FROM projects WHERE id = ?1"),
                    [&id],
                    project_from_row,
                    "read an upserted project",
                )
            })
            .await
    }

    /// One project by id, if it is registered.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn project(&self, id: &str) -> Result<Option<ProjectRow>, StoreError> {
        let id = id.to_owned();
        self.db.read(move |c| read_project(c, &id, "read a project")).await
    }

    /// Every registered project, oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn list_projects(&self) -> Result<Vec<ProjectRow>, StoreError> {
        self.db
            .read(|c| {
                query_all(
                    c,
                    &format!("SELECT {PROJECT_COLS} FROM projects ORDER BY created_at, id"),
                    [],
                    project_from_row,
                    ("prepare projects", "list projects"),
                )
            })
            .await
    }

    /// What goes before the names of the project's agents, settled on the first call and the same
    /// ever after. The first project that asks gets the plain names, unless the agents of another
    /// have them already; every other gets its id and [`PROJECT_SEPARATOR`].
    ///
    /// # Errors
    /// The write failed.
    pub async fn agent_prefix(&self, project: &str) -> Result<String, StoreError> {
        let project = project.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT OR IGNORE INTO projects (id, name, created_at, updated_at) VALUES (?1, ?1, ?2, ?2)",
                    params![project, now_ms()],
                )
                .ctx("ensure a project")?;
                let settled: Option<String> = query_value(
                    c,
                    "SELECT agent_prefix FROM projects WHERE id = ?1",
                    [&project],
                    |r| r.get(0),
                    "read how a project's agents are named",
                )?;
                if let Some(prefix) = settled {
                    return Ok(prefix);
                }
                let plain = !plainly_named(c)? && may_be_plain(c, &project)?;
                let mut tries = 1;
                loop {
                    let prefix = if plain { String::new() } else { agent_prefix(&project, tries) };
                    if crate::forget::had_prefix(c, &prefix)? {
                        tries += 1;
                        continue;
                    }
                    let taken = c
                        .execute(
                            "UPDATE OR IGNORE projects SET agent_prefix = ?2 WHERE id = ?1",
                            params![project, prefix],
                        )
                        .ctx("settle how a project's agents are named")?;
                    if taken == 1 {
                        return Ok(prefix);
                    }
                    tries += 1;
                }
            })
            .await
    }

    /// Records whether the owner wants the project running. Returns whether the project exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_project_wanted(&self, id: &str, wanted: bool) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute("UPDATE projects SET wanted = ?2 WHERE id = ?1", params![id, wanted])
                    .ctx("record whether a project is wanted")
                    .map(|n| n > 0)
            })
            .await
    }

    /// Moves a project to `state`, stamping `archived_at` on archive and clearing it otherwise.
    /// Returns whether the project exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn update_project_state(&self, id: &str, state: ProjectState) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "UPDATE projects
                     SET state = ?2, updated_at = ?3,
                         archived_at = CASE WHEN ?2 = 'archived' THEN ?3 ELSE NULL END
                     WHERE id = ?1",
                    params![id, state, now],
                )
                .ctx("update a project's state")
                .map(|n| n > 0)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NewAgent;
    use crate::testing::store;

    #[tokio::test]
    async fn projects_are_ensured_upserted_listed_and_archived() {
        let (_d, s) = store().await;
        assert!(s.list_projects().await.unwrap().is_empty());
        let p = s.ensure_project("linkshort", "Linkshort").await.unwrap();
        assert_eq!((p.id.as_str(), p.name.as_str(), p.state), ("linkshort", "Linkshort", ProjectState::Active));
        assert_eq!(s.ensure_project("linkshort", "Other name").await.unwrap().name, "Linkshort");
        let upserted = s
            .upsert_project(NewProject {
                id: "linkshort",
                name: "Link Shortener",
                description: "short links",
                config: r#"{"goal":"ship"}"#,
            })
            .await
            .unwrap();
        assert_eq!((upserted.name.as_str(), upserted.description.as_str()), ("Link Shortener", "short links"));
        assert_eq!(upserted.config, r#"{"goal":"ship"}"#);
        let created = upserted.created_at;
        assert_eq!(s.ensure_project("linkshort", "ignored").await.unwrap().created_at, created);

        let two = s
            .upsert_project(NewProject { id: "hostforge", name: "Hostforge", description: "", config: "{}" })
            .await
            .unwrap();
        assert_eq!(two.state, ProjectState::Active);
        let ids: Vec<String> = s.list_projects().await.unwrap().into_iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"linkshort".to_owned()) && ids.contains(&"hostforge".to_owned()));

        assert!(s.update_project_state("linkshort", ProjectState::Archived).await.unwrap());
        let archived = s.project("linkshort").await.unwrap().unwrap();
        assert_eq!(archived.state, ProjectState::Archived);
        assert!(archived.archived_at.is_some());
        assert!(s.update_project_state("linkshort", ProjectState::Paused).await.unwrap());
        let paused = s.project("linkshort").await.unwrap().unwrap();
        assert_eq!(paused.state, ProjectState::Paused);
        assert!(paused.archived_at.is_none());
        assert!(!s.update_project_state("missing", ProjectState::Archived).await.unwrap());
        assert!(s.project("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn the_first_project_has_plain_names_and_every_other_its_own_prefix() {
        let (_d, s) = store().await;
        assert_eq!(s.agent_prefix("Link.Short").await.unwrap(), "");
        assert_eq!(s.agent_prefix("shop").await.unwrap(), "shop_");
        // Ids that come to the same letters are kept apart, and nothing but the end has a `_`.
        assert_eq!(s.agent_prefix("my_shop").await.unwrap(), "my-shop_");
        assert_eq!(s.agent_prefix("my.shop").await.unwrap(), "my-shop-2_");
        assert_eq!(s.agent_prefix("my-shop").await.unwrap(), "my-shop-3_");
        assert_eq!(s.agent_prefix("-odd").await.unwrap(), "p-odd_");
        assert_eq!(s.agent_prefix(&"x".repeat(64)).await.unwrap(), format!("{}_", "x".repeat(32)));
        for (project, prefix) in [("Link.Short", ""), ("shop", "shop_"), ("my.shop", "my-shop-2_")] {
            assert_eq!(s.agent_prefix(project).await.unwrap(), prefix, "settled once and for all");
        }
    }

    /// A project that had agents before names said whose they are keeps their names, whoever asks
    /// first.
    #[tokio::test]
    async fn plain_names_stay_with_the_project_whose_agents_have_them() {
        let (_d, s) = store().await;
        let run_id = s.current_run("old").await.unwrap().id;
        let agent = NewAgent { id: "builder-01".into(), run_id, cluster: "b".into(), role: "builder".into() };
        s.upsert_agent(agent).await.unwrap();
        assert_eq!(s.agent_prefix("new").await.unwrap(), "new_");
        assert_eq!(s.agent_prefix("old").await.unwrap(), "");
        assert_eq!(s.agent_prefix("newer").await.unwrap(), "newer_");
    }

    #[tokio::test]
    async fn a_project_is_wanted_until_it_is_not() {
        let (_d, s) = store().await;
        assert!(!s.ensure_project("shop", "Shop").await.unwrap().wanted);
        assert!(s.set_project_wanted("shop", true).await.unwrap());
        s.update_project_state("shop", ProjectState::Paused).await.unwrap();
        assert!(s.ensure_project("shop", "Shop").await.unwrap().wanted);
        assert!(s.set_project_wanted("shop", false).await.unwrap());
        assert!(!s.project("shop").await.unwrap().unwrap().wanted);
        assert!(!s.set_project_wanted("missing", true).await.unwrap());
    }
}
