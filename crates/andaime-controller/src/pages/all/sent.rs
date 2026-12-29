//! What one socket was sent of the page, and what differs from it now.

use super::known::Shown;
use super::{AllChanges, AllPage, Change, Head, Machine, Numbers, PAGE, Seat, Whole};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const NOTHING: AllChanges<'static> =
    AllChanges { projects: Vec::new(), removed: Vec::new(), workers: None, numbers: None };

impl Shown {
    fn head(&self) -> Head<'_> {
        let Self { team, tale, .. } = self;
        Head {
            name: &team.info.name,
            status: team.info.status,
            error: team.info.error.as_deref(),
            total: team.seats.total,
            working: team.seats.working,
            goals: tale.goals,
            done_today: tale.done_today,
            news: tale.news.as_ref(),
            why: &team.seats.why,
            overseer: team.overseer.as_ref(),
        }
    }

    fn whole<'a>(&'a self, id: &'a str) -> Whole<'a> {
        Whole { id, head: self.head(), desk: &self.tale.desk, agents: &self.team.agents }
    }

    /// What of it differs from `was`; `None`: nothing.
    fn change<'a>(&'a self, id: &'a str, was: Option<&'a Self>) -> Option<Change<'a>> {
        let Some(was) = was else {
            let agents = self.team.agents.iter().collect();
            return Some(Change { id, head: Some(self.head()), desk: Some(&self.tale.desk), agents, gone: Vec::new() });
        };
        let same_team = Arc::ptr_eq(&self.team, &was.team);
        let same_tale = Arc::ptr_eq(&self.tale, &was.tale);
        if same_team && same_tale {
            return None;
        }
        let (mut agents, mut gone) = (Vec::new(), Vec::new());
        if !same_team {
            let mut before: HashMap<&str, &Seat> = was.team.agents.iter().map(|a| (a.id.as_str(), a)).collect();
            agents = self.team.agents.iter().filter(|a| before.remove(a.id.as_str()) != Some(*a)).collect();
            gone = before.into_keys().collect();
            gone.sort_unstable();
        }
        let head = Some(self.head()).filter(|head| *head != was.head());
        let desk = Some(&self.tale.desk).filter(|desk| **desk != was.tale.desk);
        let none = head.is_none() && desk.is_none() && agents.is_empty() && gone.is_empty();
        (!none).then_some(Change { id, head, desk, agents, gone })
    }
}

/// The page as a socket was sent it.
#[derive(Default)]
pub(super) struct Sent {
    pub(super) projects: BTreeMap<String, Shown>,
    pub(super) machines: Vec<Machine>,
    pub(super) numbers: Option<Numbers>,
}

impl Sent {
    pub(super) fn whole(&self) -> Result<String, serde_json::Error> {
        let projects = self.projects.iter().map(|(id, p)| p.whole(id)).collect();
        let page = AllPage { projects, workers: &self.machines, numbers: self.numbers };
        serde_json::to_string(&json!({ "type": PAGE, "data": page }))
    }

    /// The message that makes the page `was` this one; `None` if it is.
    pub(super) fn since(&self, was: &Self) -> Result<Option<String>, serde_json::Error> {
        let changes = AllChanges {
            projects: self.projects.iter().filter_map(|(id, p)| p.change(id, was.projects.get(id))).collect(),
            removed: was.projects.keys().filter(|id| !self.projects.contains_key(*id)).map(String::as_str).collect(),
            workers: (self.machines != was.machines).then_some(&self.machines),
            numbers: self.numbers.filter(|_| self.numbers != was.numbers),
        };
        if changes == NOTHING {
            return Ok(None);
        }
        serde_json::to_string(&json!({ "type": "all_changes", "data": changes })).map(Some)
    }
}
