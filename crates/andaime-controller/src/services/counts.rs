//! How often each service was asked, and by whom last: for the owner.

use super::Services;
use andaime_store::{Store, StoreError, now_ms};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Where the store's `meta` keeps the counts of a service.
const META: &str = "services.counts.";

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// What became of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fate {
    /// It was passed on, and the service answered, whatever it said.
    Allowed,
    /// The go-between did not pass it on.
    Refused,
    /// It was allowed, but no answer came.
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Count {
    /// The day of the last request that was passed on, counted from 1970 in UTC, and how many
    /// there were on it.
    day: i64,
    today: u64,
    allowed: u64,
    refused: u64,
    failed: u64,
    last_by: Option<String>,
    last_project: Option<String>,
    last_at: Option<i64>,
}

/// A service as the owner sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ServiceUse {
    pub name: String,
    /// The variable that holds its address in the project's calls.
    pub env: String,
    /// Requests that were passed on and answered, since the service was set up.
    pub allowed: u64,
    /// Requests that were not passed on: not allowed, too many, or of a call that had ended.
    pub refused: u64,
    /// Requests that were allowed but got no answer.
    pub failed: u64,
    /// When it was used last, and by whom: an agent, or `gate`. Who it was is left out when it
    /// was someone of another project.
    pub last_at: Option<i64>,
    pub last_by: Option<String>,
    /// Requests passed on since midnight UTC, and how many may be, where that is limited.
    pub today: u64,
    pub per_day: Option<u32>,
    /// How many places it has, and how many of them are not free.
    pub places: usize,
    pub places_taken: usize,
}

#[derive(Default)]
pub(super) struct Counts {
    /// By service, with whether the store knows it as it is.
    by_name: Mutex<BTreeMap<String, (Count, bool)>>,
}

impl Counts {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, (Count, bool)>> {
        self.by_name.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) async fn load(&mut self, store: &Store, service: &str) -> Result<(), StoreError> {
        let stored = store.meta(&format!("{META}{service}")).await?;
        let count = stored.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        self.lock().insert(service.to_owned(), (count, true));
        Ok(())
    }

    /// Counts a request that is about to go to `service` today, unless `per_day` have gone: then
    /// it says how many seconds are left of the day.
    pub(super) fn take_today(&self, service: &str, per_day: Option<u32>, now: i64) -> Result<(), u64> {
        let mut counts = self.lock();
        let Some((count, stored)) = counts.get_mut(service) else { return Ok(()) };
        let day = now.div_euclid(DAY_MS);
        if count.day != day {
            (count.day, count.today) = (day, 0);
        }
        if per_day.is_some_and(|most| count.today >= u64::from(most)) {
            let left = DAY_MS - now.rem_euclid(DAY_MS);
            return Err(u64::try_from(left / 1000).unwrap_or(0) + 1);
        }
        count.today += 1;
        *stored = false;
        Ok(())
    }

    /// Counts what became of a request to `service`; `user` is who asked and for which project, where known.
    pub(super) fn add(&self, service: &str, fate: Fate, user: Option<(&str, &str)>) {
        let mut counts = self.lock();
        let Some((count, stored)) = counts.get_mut(service) else { return };
        *stored = false;
        let n = match fate {
            Fate::Allowed => &mut count.allowed,
            Fate::Refused => &mut count.refused,
            Fate::Failed => &mut count.failed,
        };
        *n = n.saturating_add(1);
        if let Some((by, project)) = user {
            count.last_by = Some(by.to_owned());
            count.last_project = Some(project.to_owned());
            count.last_at = Some(now_ms());
        }
    }

    /// Writes what changed since the last time.
    pub(super) async fn save(&self, store: &Store) {
        let changed: Vec<(String, Count)> = {
            let mut counts = self.lock();
            let changed = counts.iter_mut().filter(|(_, (_, stored))| !stored);
            changed
                .map(|(name, (count, stored))| {
                    *stored = true;
                    (name.clone(), count.clone())
                })
                .collect()
        };
        for (name, count) in changed {
            let Ok(text) = serde_json::to_string(&count) else { continue };
            if let Err(e) = store.set_meta(&format!("{META}{name}"), &text).await {
                tracing::warn!(service = %name, error = %e, "could not store how often a service was used");
            }
        }
    }
}

impl Services {
    /// The services of `project` and how they are used.
    #[must_use]
    pub fn used_by(&self, project: &str) -> Vec<ServiceUse> {
        let counts = self.counts.lock();
        let day = now_ms().div_euclid(DAY_MS);
        self.of(project)
            .map(|ready| {
                let name = &ready.service.name;
                let count = counts.get(name).map(|(count, _)| count.clone()).unwrap_or_default();
                ServiceUse {
                    name: name.clone(),
                    env: ready.service.env.clone(),
                    allowed: count.allowed,
                    refused: count.refused,
                    failed: count.failed,
                    last_at: count.last_at,
                    last_by: count.last_by.filter(|_| count.last_project.as_deref() == Some(project)),
                    today: if count.day == day { count.today } else { 0 },
                    per_day: ready.service.per_day,
                    places: ready.service.places.len(),
                    places_taken: ready.places.taken(),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_ends_at_midnight() {
        let counts = Counts::default();
        counts.lock().insert("api".into(), (Count::default(), true));
        let noon = 20_000 * DAY_MS + DAY_MS / 2;
        assert_eq!(counts.take_today("api", Some(2), noon), Ok(()));
        assert_eq!(counts.take_today("api", Some(2), noon + 1), Ok(()));
        assert_eq!(counts.take_today("api", Some(2), noon + 1000), Err(12 * 3600));
        assert_eq!(counts.take_today("api", None, noon + 1000), Ok(()), "without a limit it only counts");
        assert_eq!(counts.take_today("api", Some(2), noon + DAY_MS / 2), Ok(()));
        assert_eq!(counts.lock()["api"].0.today, 1);
    }
}
