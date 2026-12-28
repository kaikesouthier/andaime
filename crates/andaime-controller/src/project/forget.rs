//! Deletes an archived project for good.
//!
//! The owner's request takes a moment, however large the project is: its folder and its repository move
//! to `<data_dir>/deleted`, and what the store has under its name goes in one write. From then on it is in
//! no list, and its name is free. The rest is cleared in the background ([`ProjectRegistry::clear_deleted`]),
//! also after a restart and on workers that were away: what its runs left in the store, the moved
//! folders, and on each worker its agents' folders and containers, its checkouts and its copy of the
//! repository. The log of who did what stays, and so do backups made before.

use super::{ProjectError, ProjectRegistry};
use andaime_store::{DeletedProject, ProjectState, StoreError, now_ms};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::Duration;

/// Where a deleted project's folders wait to be removed. They have its id and a time for a name.
const DELETED: &str = "deleted";
/// How often it looks for what is left of deleted projects, when nobody deletes one: for workers that
/// come back.
const EVERY: Duration = Duration::from_secs(600);
/// How long a worker may take: installed packages are tens of thousands of files.
const FORGET_TIMEOUT_SECS: u32 = 600;

impl ProjectRegistry {
    /// Deletes the archived project `id`. `typed` is what the owner typed to say they mean it: its id.
    ///
    /// # Errors
    /// The project is missing, not archived or named in the controller's settings, `typed` is something
    /// else, or its folders or the store failed; then it is still there.
    pub async fn delete(&self, id: &str, typed: &str) -> Result<(), ProjectError> {
        // Nobody makes a project of this name in between.
        let _creating = self.creating.lock().await;
        let _turn = self.turn(id).await?;
        let entry = self.entry(id)?;
        if entry.state != ProjectState::Archived {
            return Err(ProjectError::Conflict("only an archived project can be deleted: archive it first".into()));
        }
        if typed.trim() != id {
            return Err(ProjectError::BadRequest(format!("type `{id}` to delete it")));
        }
        let named = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            [&state.legacy, &state.default].into_iter().flatten().any(|named| named == id)
        };
        if named {
            return Err(ProjectError::Conflict(format!(
                "andaime.toml names `{id}`: take it out there and restart the controller, then delete it"
            )));
        }
        let gone = self.shared.data_dir.join(DELETED);
        let name = format!("{id}.{}", now_ms());
        let (own, repo) = (gone.join(&name), gone.join(format!("{name}.git")));
        let folder = self.shared.data_dir.join("projects").join(id);
        std::fs::create_dir_all(&gone).map_err(|e| unmoved(&gone, &e))?;
        // First the folder: with the store's row gone and it still there, the next start would list the
        // project again, as a new one.
        take_away(&folder, &own)?;
        let done = match self.shared.repos.take_away(id, &repo) {
            Ok(()) => self.shared.store.delete_project(id).await.map_err(ProjectError::from),
            Err(e) => Err(e.into()),
        };
        if let Err(e) = done {
            let back = [(&repo, self.shared.repos.path(id)?), (&own, folder)];
            for (from, to) in back {
                if from.exists()
                    && let Err(error) = std::fs::rename(from, &to)
                {
                    tracing::error!(project = %id, %error, from = %from.display(), "a project that could not be deleted is not back in its place");
                }
            }
            return Err(e);
        }
        self.state.write().unwrap_or_else(PoisonError::into_inner).entries.remove(id);
        self.bump_changes();
        self.deleted.notify_one();
        Ok(())
    }

    /// Clears what is left of deleted projects, until the controller stops.
    pub(crate) async fn forget_loop(&self) {
        let stop = &self.shared.shutdown;
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                done = self.clear_deleted() => if let Err(error) = done {
                    tracing::warn!(%error, "what a deleted project left could not be cleared; it is tried again");
                }
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = self.deleted.notified() => {}
                () = tokio::time::sleep(EVERY) => {}
            }
        }
    }

    /// One pass over everything deleted projects may have left.
    async fn clear_deleted(&self) -> Result<(), StoreError> {
        self.empty_deleted().await?;
        let store = &self.shared.store;
        for deleted in store.deleted_projects().await? {
            // The workers first: the owner looks at them, while nobody sees the rows.
            self.clear_workers(&deleted).await?;
            if !deleted.runs.is_empty() {
                let began = std::time::Instant::now();
                store.clear_deleted(&deleted).await?;
                let secs = began.elapsed().as_secs();
                tracing::info!(project = %deleted.project, secs, "what a deleted project's runs left is gone");
            }
        }
        Ok(())
    }

    /// Removes the moved folders. A controller that stopped right after it moved them deletes the project
    /// now.
    async fn empty_deleted(&self) -> Result<(), StoreError> {
        let gone = self.shared.data_dir.join(DELETED);
        let mut folders = Vec::new();
        {
            // One that is being deleted now may still have to go back to its place.
            let _creating = self.creating.lock().await;
            let Ok(read) = std::fs::read_dir(&gone) else { return Ok(()) };
            for path in read.filter_map(Result::ok).map(|entry| entry.path()) {
                let id = path.file_name().and_then(|name| name.to_str()).and_then(|name| name.split('.').next());
                let Some(id) = id else { continue };
                let row = self.shared.store.project(id).await?;
                if row.is_some_and(|row| row.state == ProjectState::Archived) && !self.contains(id) {
                    self.shared.store.delete_project(id).await?;
                }
                folders.push(path);
            }
        }
        for path in folders {
            let folder = path.clone();
            let removed = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(folder)).await;
            if let Ok(Err(error)) = removed {
                tracing::warn!(folder = %path.display(), %error, "a deleted project's folder could not be removed");
            }
        }
        Ok(())
    }

    /// Tells the connected workers that may still have something of the project to remove it.
    async fn clear_workers(&self, deleted: &DeletedProject) -> Result<(), StoreError> {
        let (store, hub) = (&self.shared.store, &self.shared.hub);
        let since: Vec<String> = store
            .list_workers()
            .await?
            .into_iter()
            .filter(|w| w.enrolled_at <= deleted.deleted_at && !deleted.workers.contains(&w.id))
            .map(|w| w.id)
            .collect();
        for worker in hub.live_workers() {
            if !worker.capabilities.forgets_projects || !since.contains(&worker.id) {
                continue;
            }
            // By now a new project may have its name, and what is under it is that one's.
            let mut input = json!({"action": "forget", "agents": deleted.agent_prefix});
            if !self.contains(&deleted.project)
                && let Some(input) = input.as_object_mut()
            {
                input.insert("project".into(), json!(deleted.project));
            }
            let answer = match hub.maintenance_repo(&worker.id, input, FORGET_TIMEOUT_SECS).await {
                Ok(answer) => answer,
                Err(error) => {
                    tracing::warn!(worker = %worker.id, project = %deleted.project, %error, "a worker still has something of a deleted project");
                    continue;
                }
            };
            let agents = answer.get("agents").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
            for agent in agents.iter().filter_map(serde_json::Value::as_str) {
                hub.remove_sandbox(&worker.id, agent).await;
            }
            store.note_deleted_on(deleted.id, &worker.id).await?;
        }
        Ok(())
    }
}

/// Moves `from` to `to`, if there is one.
fn take_away(from: &Path, to: &PathBuf) -> Result<(), ProjectError> {
    match std::fs::rename(from, to) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !from.exists() => Ok(()),
        moved => moved.map_err(|e| unmoved(from, &e)),
    }
}

fn unmoved(path: &Path, error: &std::io::Error) -> ProjectError {
    ProjectError::Conflict(format!("{} could not be moved away: {error}", path.display()))
}
