//! The desk's rules in code, which need no model and always apply: which attention items are
//! the owner's (a closed list of matters) and which are the machine's own work, which are
//! resolved, and which say the same thing.
//!
//! - **Owner or machine.** Only spend, scope, approval, security and infrastructure matters are
//!   the owner's. Stuck or paused agents, failed tools, sent-back or held tasks, re-plans, flaky
//!   checks, timeouts, placement and idle agents are the machine's: they never become a card,
//!   and the desk hands those nobody else acts on back to the overseer.
//! - **Resolved items leave.** A failed tool call is resolved once its agent has a call succeed,
//!   starts a new session (a restart or a resume) or its task moves on; a watchdogs' pause once
//!   the agent works again; a task's gate event once the task changes; a worker gone offline
//!   once it is back; a budget alarm once the day turns or the spend is back under it.
//! - **Duplicates collapse** into the newest, with a count.

use crate::overview::{HEALTH_CLEARED_PREFIX, HEALTH_EVENT_KIND};
use crate::run::Spend;
use crate::run::SpendState;
use crate::run::budget::{BALANCE_EVENT, utc_day};
use andaime_store::{AgentState, AttentionFacts, EventRow, Level, Matter, Store, StoreError, TaskState};
use std::collections::{HashMap, HashSet};

/// The newest notable events the rules read: enough to hold what is still open behind a burst
/// of failed calls or health episodes.
const WINDOW: u32 = 400;
/// The owner's own kinds are read apart, so a burst of the machine's never hides them.
const OWNER_WINDOW: u32 = 200;
/// The kinds whose events can be the owner's.
const OWNER_KINDS: [&str; 7] = ["budget", "owner", "enroll", "worker", "agent", "overseer", "desk"];

/// Whose an item is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Only the owner decides it.
    Owner(Matter),
    /// The machine resolves it by itself.
    Machine,
}

/// One attention item after the rules: the newest of identical events, with how many there were.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub event: EventRow,
    pub class: Class,
    pub count: u32,
    /// Every event it stands for, newest first.
    pub ids: Vec<i64>,
    /// Every one of them is surely about this run's project (see [`keep_own`]).
    pub own: bool,
}

/// The open items, newest first, the owner's apart from the machine's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Triage {
    pub owner: Vec<Item>,
    pub machine: Vec<Item>,
}

impl Triage {
    /// Only the items surely about this run's project: what someone who may read the project and
    /// not the machine sees.
    #[must_use]
    pub fn own(&self) -> Self {
        let own = |items: &[Item]| items.iter().filter(|i| i.own).cloned().collect();
        Self { owner: own(&self.owner), machine: own(&self.machine) }
    }

    /// The owner's open items by event id, every event of each.
    #[must_use]
    pub fn owner_ids(&self) -> HashMap<i64, Matter> {
        self.owner
            .iter()
            .filter_map(|i| match i.class {
                Class::Owner(m) => Some(i.ids.iter().map(move |id| (*id, m))),
                Class::Machine => None,
            })
            .flatten()
            .collect()
    }
}

/// What the rules read besides the events.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub store: AttentionFacts,
    /// The workers online now.
    pub online: HashSet<String>,
    /// When each worker was last connected.
    pub seen: HashMap<String, i64>,
    /// The budgeted accounts' day.
    pub spend: Vec<Spend>,
    pub now_ms: i64,
    /// Event ids covered by answered, closed or merged desk cards: settled, so they never
    /// reappear as fresh attention items (or trigger a new desk pass after a restart).
    pub settled_covers: HashSet<i64>,
    /// Event ids surely about this run's project.
    pub own: HashSet<i64>,
}

/// What an event is about, when its kind names something of a project. The others name a matter,
/// an account, a token or the controller, which are the machine's; a health episode names its
/// rule, and after it the agent, if it is about one.
fn about(e: &EventRow) -> Option<&str> {
    match e.kind.as_str() {
        "owner" | "budget" | BALANCE_EVENT | "enroll" | "token" | "controller" => None,
        HEALTH_EVENT_KIND => e.subject.split_once(':').map(|(_, agent)| agent),
        _ => Some(&e.subject),
    }
}

/// Takes out the events about another project than the run's, and returns the ids of those surely
/// about this one. An event that is of no run may be from before events said so: then its subject
/// tells (a task, an agent, a card). What nothing places, such as a worker's, stays in the list
/// and out of the ids; so does what this run says of the machine.
///
/// # Errors
/// The store failed.
pub async fn keep_own(store: &Store, run_id: i64, events: &mut Vec<EventRow>) -> Result<HashSet<i64>, StoreError> {
    let subjects: HashSet<&str> = events.iter().filter_map(about).collect();
    let ours = store.subjects_in_project(run_id, subjects.into_iter().map(str::to_owned).collect()).await?;
    let whose = |e: &EventRow| about(e).and_then(|subject| ours.get(subject).copied());
    events.retain(|e| e.run_id.map_or_else(|| whose(e) != Some(false), |run| run == run_id));
    Ok(events.iter().filter(|e| whose(e) == Some(true)).map(|e| e.id).collect())
}

/// Reads the newest notable events of the run's project and the machine (the balance alarm aside:
/// the Overview shows it from the live balance) and what the rules need, and sorts them.
///
/// # Errors
/// The store failed.
pub async fn gather(
    store: &Store,
    run_id: i64,
    online: HashSet<String>,
    spend: Vec<Spend>,
    now_ms: i64,
) -> Result<Triage, StoreError> {
    let mut events = store.notable_events_except(BALANCE_EVENT, WINDOW).await?;
    let seen: HashSet<i64> = events.iter().map(|e| e.id).collect();
    let owner_kinds = OWNER_KINDS.map(str::to_owned).to_vec();
    for e in store.notable_events_of(owner_kinds, OWNER_WINDOW).await? {
        if !seen.contains(&e.id) {
            events.push(e);
        }
    }
    events.sort_by_key(|e| std::cmp::Reverse(e.id));
    let own = keep_own(store, run_id, &mut events).await?;
    let settled_covers = store.settled_covers(run_id).await?;
    // The rules ask about the subjects of these kinds only (see `resolved`).
    let subjects: HashSet<&str> = events
        .iter()
        .filter(|e| !settled_covers.contains(&e.id))
        .filter(|e| matches!(e.kind.as_str(), "exec" | "watch" | "agent" | "gate" | "task"))
        .map(|e| e.subject.as_str())
        .collect();
    let facts = store.attention_facts(run_id, subjects.into_iter().map(str::to_owned).collect()).await?;
    let seen = store.list_workers().await?.into_iter().filter_map(|w| Some((w.id, w.last_seen_at?))).collect();
    Ok(triage(events, &Facts { store: facts, online, seen, spend, now_ms, settled_covers, own }))
}

/// Whose an event is. A flag the overseer raised carries its matter as its subject.
#[must_use]
pub fn classify(e: &EventRow) -> Class {
    let starts = |p: &str| e.title.starts_with(p);
    match e.kind.as_str() {
        "budget" | BALANCE_EVENT => Class::Owner(Matter::Spend),
        // Flags from before flags named a matter are the run's scope: the overseer wrote them
        // for the owner.
        "owner" => Class::Owner(e.subject.parse().unwrap_or(Matter::Scope)),
        "enroll" if severe(e.level) => Class::Owner(Matter::Security),
        "worker" if e.title.ends_with("went offline") => Class::Owner(Matter::Infrastructure),
        // No online worker can run the agent's sandbox: only the owner provides one.
        "agent" if starts("No worker can take") => Class::Owner(Matter::Infrastructure),
        "overseer" | "desk" if starts("No model is configured") => Class::Owner(Matter::Infrastructure),
        _ => Class::Machine,
    }
}

/// A warning or worse.
fn severe(level: Level) -> bool {
    matches!(level, Level::Warn | Level::Bad)
}

/// Whether an open item is resolved by what happened since.
#[must_use]
pub fn resolved(e: &EventRow, facts: &Facts) -> bool {
    let agent = facts.store.agents.get(&e.subject);
    let after = |t: i64| t > e.at;
    match e.kind.as_str() {
        // A failed call of an agent: it succeeded since, restarted or resumed, or its task moved
        // on. A call that was not an agent's (the owner's, the gate's) stays.
        "exec" => match agent {
            Some(a) => {
                facts.store.last_ok_call.get(&e.subject).is_some_and(|t| after(*t))
                    || after(a.session_started)
                    || a.task_id.as_ref().is_none_or(|t| task_moved(facts, t, e.at))
            }
            None => false,
        },
        // A pause of the watchdogs or the rules: the agent works again, or the agent is gone.
        "watch" => agent.is_none_or(|a| a.state != AgentState::Paused || after(a.session_started)),
        // No worker could take the agent: it has one now, or it is gone.
        "agent" if e.title.starts_with("No worker can take") => agent.is_none_or(|a| a.worker_id.is_some()),
        "gate" | "task" => task_moved(facts, &e.subject, e.at),
        // It is there, or was since. Seen live: in the seconds after a restart nobody is connected yet, and nine
        // projects told their owner that seven workers keep dropping, by what had happened days ago.
        "worker" if e.title.ends_with("went offline") => {
            facts.online.contains(&e.subject) || facts.seen.get(&e.subject).is_some_and(|t| after(*t))
        }
        // With no budgeted provider there is no spend to watch: every spend item is resolved.
        "owner" if e.subject.parse::<Matter>().ok() == Some(Matter::Spend) => facts.spend.is_empty(),
        "budget" => {
            facts.spend.is_empty()
                || utc_day(e.at) != utc_day(facts.now_ms)
                || facts.spend.iter().find(|s| s.provider == e.subject).is_some_and(|s| match e.level {
                    Level::Bad => s.state != SpendState::Capped,
                    _ => s.state == SpendState::Normal,
                })
        }
        "overseer" | "desk" if e.title.contains("waits for tomorrow") => utc_day(e.at) != utc_day(facts.now_ms),
        _ => false,
    }
}

/// Whether a task changed since `at`, or is no longer in the run.
fn task_moved(facts: &Facts, task: &str, at: i64) -> bool {
    match facts.store.tasks.get(task) {
        Some((state, updated)) => *updated > at || matches!(state, TaskState::Merged | TaskState::Replaced),
        None => true,
    }
}

/// Sorts events (newest first) into the owner's and the machine's open items: resolved ones
/// leave, identical ones collapse into the newest with a count. A health issue's enter event
/// stays open until a newer clear event with the same subject arrives.
#[must_use]
pub fn triage(events: Vec<EventRow>, facts: &Facts) -> Triage {
    let mut out = Triage::default();
    let mut index: HashMap<(Level, String, String, String), (bool, usize)> = HashMap::new();
    // Events arrive newest first: a clear resolves the older enter events of its subject, not a
    // newer enter that follows it (a later episode).
    let mut cleared: HashSet<String> = HashSet::new();
    for e in events {
        if facts.settled_covers.contains(&e.id) {
            continue;
        }
        if e.kind == HEALTH_EVENT_KIND {
            if e.title.starts_with(HEALTH_CLEARED_PREFIX) {
                cleared.insert(e.subject.clone());
                continue;
            }
            if cleared.contains(&e.subject) {
                continue;
            }
        }
        if resolved(&e, facts) {
            continue;
        }
        let key = (e.level, e.kind.clone(), e.title.clone(), e.detail.clone());
        let class = classify(&e);
        let owner = matches!(class, Class::Owner(_));
        if let Some(&(was_owner, i)) = index.get(&key) {
            let list = if was_owner { &mut out.owner } else { &mut out.machine };
            if let Some(item) = list.get_mut(i) {
                item.own &= facts.own.contains(&e.id);
                item.count = item.count.saturating_add(1);
                item.ids.push(e.id);
            }
            continue;
        }
        let list = if owner { &mut out.owner } else { &mut out.machine };
        index.insert(key, (owner, list.len()));
        list.push(Item { ids: vec![e.id], own: facts.own.contains(&e.id), event: e, class, count: 1 });
    }
    out
}

/// Whether the machine's item is one no other part acts on, so the desk hands it back to the
/// overseer: gate send-backs, holds, and task or plan problems that stay open. The watchdogs' own
/// holds, the run's end, health episodes and the control agents' own events already reach the
/// overseer; whoever made a call that failed has its error; and that the feeder asked for work, or
/// waits, is how it should be.
#[must_use]
pub fn hand_back(item: &Item) -> bool {
    match item.event.kind.as_str() {
        "task" | "gate" => true,
        "plan" => matches!(item.event.level, Level::Warn | Level::Bad),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::AgentFact;

    fn event(id: i64, at: i64, level: Level, kind: &str, subject: &str, title: &str) -> EventRow {
        EventRow {
            run_id: None,
            id,
            at,
            level,
            kind: kind.into(),
            subject: subject.into(),
            title: title.into(),
            detail: String::new(),
            link: String::new(),
        }
    }

    fn agent(state: AgentState, task: Option<&str>, session_started: i64) -> AgentFact {
        AgentFact { state, worker_id: Some("w-01".into()), task_id: task.map(str::to_owned), session_started }
    }

    fn facts() -> Facts {
        let mut f = Facts { now_ms: 1_000_000, ..Facts::default() };
        f.store.agents.insert("builder-03".into(), agent(AgentState::Tool, Some("T-004"), 100));
        f.store.tasks.insert("T-004".into(), (TaskState::Running, 100));
        f
    }

    fn titles(items: &[Item]) -> Vec<(&str, u32)> {
        items.iter().map(|i| (i.event.title.as_str(), i.count)).collect()
    }

    #[test]
    fn a_stale_tool_failure_resolves_once_its_agent_goes_on() {
        let failed = event(1, 500, Level::Note, "exec", "builder-03", "shell of builder-03 failed on w-01");
        let f = facts();
        assert!(!resolved(&failed, &f), "nothing happened since");
        assert_eq!(classify(&failed), Class::Machine, "a failed tool is the machine's");

        let mut ok = facts();
        ok.store.last_ok_call.insert("builder-03".into(), 600);
        assert!(resolved(&failed, &ok), "a later call succeeded");
        let mut early = facts();
        early.store.last_ok_call.insert("builder-03".into(), 400);
        assert!(!resolved(&failed, &early), "the success came before the failure");

        let mut restarted = facts();
        restarted.store.agents.insert("builder-03".into(), agent(AgentState::Thinking, Some("T-004"), 700));
        assert!(resolved(&failed, &restarted), "a new session started");

        let mut moved = facts();
        moved.store.tasks.insert("T-004".into(), (TaskState::Gate, 800));
        assert!(resolved(&failed, &moved), "its task moved on");
        let mut idle = facts();
        idle.store.agents.insert("builder-03".into(), agent(AgentState::Idle, None, 100));
        assert!(resolved(&failed, &idle), "it has no task any more");

        let owners = event(2, 500, Level::Note, "exec", "w-01", "shell on w-01 failed");
        assert!(!resolved(&owners, &ok), "a call that was not an agent's stays");

        let t = triage(vec![failed], &ok);
        assert!(t.owner.is_empty() && t.machine.is_empty(), "a resolved item leaves the list");
    }

    #[test]
    fn items_covered_by_a_settled_card_leave_attention() {
        let mut f = facts();
        f.settled_covers.extend([2, 3]);
        let events = vec![
            event(1, 900, Level::Warn, "owner", "infrastructure", "A worker is broken"),
            event(2, 800, Level::Warn, "owner", "infrastructure", "An answered ask"),
            event(3, 700, Level::Note, "exec", "w-01", "shell on w-01 failed"),
        ];
        let t = triage(events, &f);
        assert_eq!(titles(&t.owner), [("A worker is broken", 1)]);
        assert!(t.machine.is_empty(), "a settled machine event does not come back either");
    }

    #[test]
    fn identical_items_collapse_into_the_newest_with_a_count() {
        let mut f = facts();
        f.spend = vec![Spend {
            provider: "deepseek".into(),
            day: String::new(),
            dollars: 4.0,
            target: 2.0,
            cap: 5.0,
            balance: None,
            balance_shared: true,
            balance_floor: None,
            state: SpendState::Warn,
        }];
        let events = vec![
            event(5, 900, Level::Note, "exec", "w-01", "shell on w-01 failed"),
            event(4, 800, Level::Warn, "budget", "deepseek", "deepseek spend is past its daily target"),
            event(3, 700, Level::Note, "exec", "w-01", "shell on w-01 failed"),
            event(2, 600, Level::Note, "exec", "w-01", "shell on w-01 failed"),
            event(1, 500, Level::Warn, "budget", "deepseek", "deepseek spend is past its daily target"),
        ];
        let t = triage(events, &f);
        assert_eq!(titles(&t.machine), [("shell on w-01 failed", 3)]);
        assert_eq!(
            (t.machine[0].event.id, t.machine[0].ids.as_slice()),
            (5, [5, 3, 2].as_slice()),
            "the newest stands for them"
        );
        assert_eq!(titles(&t.owner), [("deepseek spend is past its daily target", 2)]);
        assert_eq!(t.owner_ids(), HashMap::from([(4, Matter::Spend), (1, Matter::Spend)]));
    }

    #[test]
    fn only_the_owners_matters_are_the_owners() {
        let owner = [
            (event(1, 1, Level::Bad, "budget", "deepseek", "deepseek reached its daily cap"), Matter::Spend),
            (event(2, 1, Level::Warn, "owner", "approval", "The DNS zone needs your account"), Matter::Approval),
            (event(3, 1, Level::Warn, "owner", "overseer", "An old flag"), Matter::Scope),
            (event(4, 1, Level::Warn, "enroll", "t", "Refused a worker enrollment from 10.0.0.9"), Matter::Security),
            (event(5, 1, Level::Warn, "worker", "w-02", "Worker w-02 went offline"), Matter::Infrastructure),
            (event(6, 1, Level::Warn, "agent", "builder-01", "No worker can take builder-01"), Matter::Infrastructure),
        ];
        for (e, matter) in owner {
            assert_eq!(classify(&e), Class::Owner(matter), "{}", e.title);
        }
        let machine = [
            event(7, 1, Level::Warn, "watch", "builder-17", "builder-17 paused by the watchdogs"),
            event(8, 1, Level::Note, "gate", "T-212", "The merge gate sent back T-212"),
            event(9, 1, Level::Warn, "gate", "T-212", "The merge gate held T-212"),
            event(10, 1, Level::Note, "exec", "builder-01", "shell of builder-01 failed on w-01"),
            event(11, 1, Level::Warn, "plan", "master-plan", "The plan master did not finish"),
            event(12, 1, Level::Warn, "overseer", "overseer", "An overseer review did not finish"),
            event(13, 1, Level::Warn, "run", "demo", "Every task is merged but the done-test fails on main"),
        ];
        for e in &machine {
            assert_eq!(classify(e), Class::Machine, "{}", e.title);
        }
        let handed: Vec<i64> = machine
            .into_iter()
            .map(|event| Item { ids: vec![event.id], event, class: Class::Machine, count: 1, own: true })
            .filter(hand_back)
            .map(|i| i.event.id)
            .collect();
        assert_eq!(handed, [8, 9, 11], "the severe gate hold is handed back; what already reaches the overseer is not");
    }

    #[test]
    fn owner_alarms_resolve_when_the_cause_is_gone() {
        let mut f = facts();
        let offline = event(1, 500, Level::Warn, "worker", "w-02", "Worker w-02 went offline");
        assert!(!resolved(&offline, &f));
        f.online.insert("w-02".into());
        assert!(resolved(&offline, &f), "it is back");
        let mut f = Facts { seen: HashMap::from([("w-02".to_owned(), 500)]), ..facts() };
        assert!(!resolved(&offline, &f), "it was last seen when it left");
        f.seen.insert("w-02".into(), 501);
        assert!(resolved(&offline, &f), "it was back, and nobody is connected right after a restart");

        let day = 86_400_000;
        let target = event(2, day + 10, Level::Warn, "budget", "deepseek", "deepseek spend is past its daily target");
        let capped = event(3, day + 20, Level::Bad, "budget", "deepseek", "deepseek reached its daily cap");
        let mut f = Facts { now_ms: day + 30, ..facts() };
        let spend = |state| Spend {
            provider: "deepseek".into(),
            day: String::new(),
            dollars: 1.0,
            target: 2.0,
            cap: 5.0,
            balance: None,
            balance_shared: true,
            balance_floor: None,
            state,
        };
        f.spend = vec![spend(SpendState::Capped)];
        assert!(!resolved(&target, &f) && !resolved(&capped, &f));
        f.spend = vec![spend(SpendState::Warn)];
        assert!(!resolved(&target, &f) && resolved(&capped, &f), "under the cap again");
        f.now_ms = 2 * day + 1;
        assert!(resolved(&target, &f), "a new UTC day starts a new budget");

        let owner_spend = event(5, day + 15, Level::Warn, "owner", "spend", "The provider hit its daily cap");
        assert!(!resolved(&owner_spend, &f), "a spend flag stays while a budget is watched");
        let none = Facts { now_ms: day + 30, ..facts() };
        assert!(
            resolved(&owner_spend, &none) && resolved(&target, &none) && resolved(&capped, &none),
            "with no budgeted provider every spend item is moot"
        );

        let paused = event(4, 500, Level::Warn, "watch", "builder-03", "builder-03 paused by the watchdogs");
        let mut f = facts();
        f.store.agents.insert("builder-03".into(), agent(AgentState::Paused, Some("T-004"), 100));
        assert!(!resolved(&paused, &f));
        f.store.agents.insert("builder-03".into(), agent(AgentState::Thinking, Some("T-004"), 100));
        assert!(resolved(&paused, &f), "it works again");
    }

    /// Project ids may be `w-01`, and worker ids are `w-01`, `w-02`, …: a worker event must not
    /// become surely the project's own, and its details must stay hidden from project members.
    #[tokio::test]
    async fn a_worker_event_is_not_own_when_a_project_has_the_workers_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let run_id = store.current_run("w-01").await.unwrap().id;
        store
            .create_token(andaime_store::NewToken {
                id: "t",
                secret: "s",
                label: "",
                max_uses: 1,
                ttl: std::time::Duration::from_secs(60),
            })
            .await
            .unwrap();
        let enrolled = store
            .enroll_worker(
                andaime_store::Enrollment {
                    token_id: "t".into(),
                    secret: "s".into(),
                    name: "vm".into(),
                    capabilities: serde_json::json!({}),
                },
                |id| Ok((String::new(), format!("fp-{id}"))),
            )
            .await
            .unwrap();
        assert!(
            matches!(enrolled, andaime_store::EnrollOutcome::Enrolled { ref worker_id, .. } if worker_id == "w-01"),
            "{enrolled:?}"
        );
        let id = store
            .add_event(andaime_store::NewEvent {
                level: Level::Warn,
                kind: "worker",
                subject: "w-01".into(),
                title: "Worker w-01 went offline".into(),
                detail: "from 10.0.0.7".into(),
                link: "fleet",
            })
            .await
            .unwrap();
        let triage = gather(&store, run_id, HashSet::new(), Vec::new(), 1_000_000).await.unwrap();
        let item = triage.owner.iter().find(|i| i.ids.contains(&id)).expect("the worker event stays in the list");
        assert!(!item.own, "a worker event is not surely the project's own");
        let own = triage.own();
        assert!(
            own.owner.is_empty() && own.machine.is_empty(),
            "a project member does not see the worker event: {own:?}"
        );
        let mut events = vec![event(id, 1_000, Level::Warn, "worker", "w-01", "Worker w-01 went offline")];
        let own = keep_own(&store, run_id, &mut events).await.unwrap();
        assert_eq!(events.len(), 1, "it stays in the list as the machine's");
        assert!(own.is_empty(), "and is not marked the project's own");
    }
}
