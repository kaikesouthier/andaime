//! What the owner changed of the project that stands in Andaime's own settings file.
//!
//! Each other project has a file of its own, which is written when the owner changes something. This one shares
//! `andaime.toml` with everything else, and Andaime only reads that. So the store keeps the changed settings, beside what
//! the file said at that moment. At the next start they count where the file still says the same, and the file does where
//! it says something new: what was changed last counts, wherever that was. Seen live: after each restart a project was
//! back at half of its part of the models.

use crate::config::ProjectConfig;
use andaime_store::{Store, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Serialize, Deserialize)]
struct Changed {
    /// What the file said when the owner changed something.
    file: Value,
    settings: Value,
}

fn key(project: &str) -> String {
    format!("project.changed.{project}")
}

/// Keeps `settings`, which the owner made of what the file says.
pub(super) async fn keep(store: &Store, file: &ProjectConfig, settings: &ProjectConfig) -> Result<(), StoreError> {
    let text = |changed| serde_json::to_string(&changed).map_err(|_| StoreError::Encode("project config"));
    let value = |of| serde_json::to_value(of).map_err(|_| StoreError::Encode("project config"));
    let changed = Changed { file: value(file)?, settings: value(settings)? };
    store.set_meta(&key(file.id()), &text(changed)?).await
}

/// The settings of the project in `file` with what the owner changed; `None` where they changed nothing.
pub(super) async fn recall(store: &Store, file: &ProjectConfig) -> Result<Option<ProjectConfig>, StoreError> {
    let Some(text) = store.meta(&key(file.id())).await? else { return Ok(None) };
    match read(&text, file) {
        Ok(settings) => Ok(Some(settings)),
        Err(error) => {
            tracing::warn!(project = file.id(), %error, "what the owner changed cannot be read; the settings file counts");
            Ok(None)
        }
    }
}

fn read(text: &str, file: &ProjectConfig) -> Result<ProjectConfig, serde_json::Error> {
    let changed: Changed = serde_json::from_str(text)?;
    // Through text as the other was, or a number may differ in its last digit.
    let now: Value = serde_json::from_str(&serde_json::to_string(file)?)?;
    let settings: ProjectConfig = serde_json::from_value(newest(&changed.file, &now, changed.settings))?;
    Ok(ProjectConfig { base_dir: file.base_dir.clone(), source: file.source.clone(), ..settings })
}

/// `changed`, but what the file says `now` wherever that is not what it said `then`.
fn newest(then: &Value, now: &Value, changed: Value) -> Value {
    match (then, now, changed) {
        (then, now, changed) if then == now => changed,
        (Value::Object(then), Value::Object(now), Value::Object(mut changed)) => {
            let names: BTreeSet<&String> = then.keys().chain(now.keys()).collect();
            for name in names {
                let (was, is) = (then.get(name), now.get(name));
                if was == is {
                    continue;
                }
                let value = match (was, is, changed.remove(name)) {
                    (Some(was), Some(is), Some(changed)) => Some(newest(was, is, changed)),
                    (_, is, _) => is.cloned(),
                };
                if let Some(value) = value {
                    changed.insert(name.clone(), value);
                }
            }
            Value::Object(changed)
        }
        (_, now, _) => now.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_was_changed_last_counts() {
        let then = json!({"weight": 1.0, "goal": "a", "gate": {"size": 4, "owned": []}, "old": 1});
        let changed =
            json!({"weight": 2.0, "goal": "a", "gate": {"size": 8, "owned": ["ci.sh"]}, "old": 1, "model": "m"});
        assert_eq!(newest(&then, &then, changed.clone()), changed, "the file is as it was");
        let now = json!({"weight": 1.0, "goal": "b", "gate": {"size": 6, "owned": []}, "new": true});
        let both =
            json!({"weight": 2.0, "goal": "b", "gate": {"size": 6, "owned": ["ci.sh"]}, "new": true, "model": "m"});
        assert_eq!(newest(&then, &now, changed), both);
    }

    #[test]
    fn what_the_owner_took_away_stays_away_until_the_file_says_something_new() {
        let (then, changed) = (json!({"test": "true"}), json!({}));
        assert_eq!(newest(&then, &then, changed.clone()), json!({}));
        assert_eq!(newest(&then, &json!({"test": "make"}), changed), json!({"test": "make"}));
    }

    #[tokio::test]
    async fn settings_that_cannot_be_read_leave_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).await.unwrap();
        let mut file = ProjectConfig::default();
        file.project.name = "shop".into();
        assert!(recall(&store, &file).await.unwrap().is_none(), "nothing changed");
        let mine = |weight| {
            let mut mine = file.clone();
            mine.project.weight = weight;
            mine
        };
        keep(&store, &file, &mine(0.7)).await.unwrap();
        assert_eq!(recall(&store, &file).await.unwrap().map(|c| c.project.weight), Some(0.7));
        store.set_meta("project.changed.shop", r#"{"file": {}, "settings": {"unknown": 1}}"#).await.unwrap();
        assert!(recall(&store, &mine(1.0)).await.unwrap().is_none());
    }
}
