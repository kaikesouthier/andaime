//! A worker that stays away does not keep its agents: they go on on another one.
//!
//! An agent waits for its worker, which has its checkout. After a restart, an update or a short cut
//! of the network it goes on there with everything it has. If the machine is gone it would wait for
//! good: every call of its waits its whole time, fails, and is tried again.
//!
//! What such an agent changed since it last pushed is lost, so nobody leaves early, nobody leaves
//! while there is nowhere to go, and a worker that somebody drains, updates or repairs is left to
//! them ([`super::ops`], [`super::update`]).

use super::{Hub, ops};
use andaime_store::{Level, NewEvent, StoreError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The times agents leave a worker by.
#[derive(Clone, Copy, Debug)]
struct Limits {
    /// How long a worker is away before its agents go on without it.
    away: Duration,
    /// How long a worker must be back itself before it takes agents of one that is not.
    back: Duration,
}

const LIMITS: Limits = Limits {
    // Whatever passes by itself is over by then: a restart or a new version takes a minute or two,
    // one with too much to do is back within four (`COMES_BACK`), and so are most cuts of the
    // network. To wait longer only costs: until they leave, all that these agents ask for fails.
    away: Duration::from_secs(10 * 60),
    // After a cut on the controller's side all workers were away, and they come back one by one: the
    // first must not get everybody. Each tries again every half minute at the latest.
    back: Duration::from_secs(2 * 60),
};
/// How often the hub looks for workers that stay away.
const LOOK_EVERY: Duration = Duration::from_secs(30);

/// A worker that is away.
#[derive(Debug)]
pub(super) struct Gone {
    /// When it was first seen to be: with the controller's own start at the earliest.
    since: Instant,
    /// The agents that went on elsewhere since. Their sandboxes may still run on it.
    left: BTreeSet<String>,
}

/// Lets the agents of workers that stay away go on elsewhere, until `stop`.
pub(crate) async fn gone_loop(hub: Arc<Hub>, stop: CancellationToken) {
    let mut tick = tokio::time::interval(LOOK_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            _ = tick.tick() => {}
        }
        if let Err(e) = hub.free_gone(LIMITS).await {
            tracing::warn!(error = %e, "could not look for workers that stay away");
        }
    }
}

impl Hub {
    fn gone(&self) -> MutexGuard<'_, BTreeMap<String, Gone>> {
        self.gone.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets the agents of every run at work go on elsewhere whose worker has been away for longer
    /// than `limits` allows. One event says so for each worker, and none when nobody could go.
    async fn free_gone(&self, limits: Limits) -> Result<(), StoreError> {
        for (worker, away) in self.long_gone(limits.away).await? {
            let just_back = self.connected_within(limits.back);
            let mut left = Vec::new();
            for supervisor in self.supervisors() {
                // A run that winds down leaves its agents where they are; the next start looks again.
                if self.ops_stop.is_cancelled() {
                    break;
                }
                match supervisor.leave_gone(&worker, &just_back).await {
                    Ok(agents) => left.extend(agents),
                    Err(e) => {
                        tracing::warn!(%worker, run = supervisor.run_id(), error = %e, "agents could not leave a worker that is gone");
                    }
                }
            }
            if left.is_empty() {
                continue;
            }
            let go_on = if left.len() == 1 { "agent goes on" } else { "agents go on" };
            let event = NewEvent {
                level: Level::Warn,
                kind: "worker",
                subject: worker.clone(),
                title: format!(
                    "Agents of {worker} go on elsewhere: it has been away for {} minutes",
                    away.as_secs() / 60
                ),
                detail: format!(
                    "{} {go_on} from the last pushed commit, without what changed since then: {}",
                    left.len(),
                    left.join(", ")
                ),
                link: "fleet",
            };
            if let Some(gone) = self.gone().get_mut(&worker) {
                gone.left.extend(left);
            }
            self.event(event).await;
        }
        Ok(())
    }

    /// The workers that have been away for `limit` or longer, and how long, without those that
    /// somebody sees to. All enrolled ones are watched, also those without agents: an agent that is
    /// resumed on one that has long been away does not wait again.
    async fn long_gone(&self, limit: Duration) -> Result<Vec<(String, Duration)>, StoreError> {
        let mut workers = self.store.list_workers().await?;
        workers.retain(|w| !self.is_connected(&w.id));
        let now = Instant::now();
        let away: BTreeMap<String, Duration> = {
            let mut gone = self.gone();
            gone.retain(|id, _| workers.iter().any(|w| w.id == *id));
            for w in &workers {
                gone.entry(w.id.clone()).or_insert_with(|| Gone { since: now, left: BTreeSet::new() });
            }
            gone.iter().map(|(id, gone)| (id.clone(), now.duration_since(gone.since))).collect()
        };
        let seen_to = ops::seen_to(&self.store.active_worker_operations().await?);
        workers.retain(|w| !w.draining && !seen_to.contains(&w.id) && !self.leaves(&w.id));
        let long = workers.into_iter().filter_map(|w| Some((away.get(&w.id).copied()?, w.id)));
        Ok(long.filter(|(away, _)| *away >= limit).map(|(away, id)| (id, away)).collect())
    }

    /// The workers whose connection is younger than `time`.
    fn connected_within(&self, time: Duration) -> BTreeSet<String> {
        let conns = self.conns();
        conns.iter().filter(|(_, c)| c.tx.is_some() && c.connected.elapsed() < time).map(|(id, _)| id.clone()).collect()
    }

    /// `worker` is connected again. Returns the agents that went on elsewhere meanwhile.
    pub(super) fn is_back(&self, worker: &str) -> BTreeSet<String> {
        self.gone().remove(worker).map(|gone| gone.left).unwrap_or_default()
    }

    /// Has `worker`, which is back, remove the sandboxes of the agents that `left` it meanwhile, with
    /// whatever they had started there. Their checkouts stay until their tasks are over.
    pub(super) async fn clear_left(&self, worker: &str, left: BTreeSet<String>) {
        for agent in left {
            // It may have been placed here again since.
            let here = match self.store.agent(&agent).await {
                Ok(row) => row.is_some_and(|a| a.worker_id.as_deref() == Some(worker)),
                Err(e) => {
                    tracing::warn!(%agent, error = %e, "could not read where an agent is");
                    true
                }
            };
            if !here {
                self.remove_sandbox(worker, &agent).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::enroll_as;
    use super::*;
    use crate::run::RunCtx;
    use crate::run::host::{HubLink, WorkerLink};
    use crate::run::supervisor::Supervisor;
    use crate::run::testkit::{Kit, call_answer, text};
    use crate::run::tools::agent_tools;
    use andaime_core::{ChatMessage, ToolOutput};
    use andaime_proto::{Capabilities, ControllerMsg, SandboxCaps};
    use andaime_store::{AgentRow, AgentState, EventRow, NewTask, TaskData};
    use serde_json::{Value, json};
    use std::sync::Mutex;

    const PATIENCE: Duration = Duration::from_secs(30);
    /// Everyone who is away is gone, and who is back may take their agents at once.
    const AT_ONCE: Limits = Limits { away: Duration::ZERO, back: Duration::ZERO };
    const HOUR: Duration = Duration::from_secs(3600);

    /// What a worker was sent, in order.
    type Sent = Arc<Mutex<Vec<ControllerMsg>>>;

    /// Connects `worker` as one that has none of the checkouts yet. It answers like a real one, but a
    /// `write` never ends, nor does a shell command `wait`.
    fn connect(hub: &Arc<Hub>, worker: &str) -> Sent {
        let sandbox = SandboxCaps { ready: true, ..SandboxCaps::default() };
        let mut rx = hub.attach(worker, Capabilities { sandbox, ..Capabilities::default() });
        let sent = Sent::default();
        let (hub, worker, seen) = (Arc::clone(hub), worker.to_owned(), Arc::clone(&sent));
        tokio::spawn(async move {
            let mut checkouts = BTreeSet::new();
            while let Some(msg) = rx.recv().await {
                seen.lock().unwrap().push(msg.clone());
                let ControllerMsg::Exec { exec_id, tool, input, cwd, .. } = msg else { continue };
                let cwd = cwd.unwrap_or_default();
                let answer = match (tool.as_str(), input["action"].as_str(), input["command"].as_str()) {
                    ("write", ..) | ("shell", _, Some("wait")) => continue,
                    ("repo", Some("checkout"), _) => {
                        checkouts.insert(input["dir"].as_str().unwrap().to_owned());
                        ToolOutput::ok(json!({"dir": input["dir"], "head": "c0ffee", "from": "pushed"}).to_string())
                    }
                    ("repo", Some("checkout_status"), _) => ToolOutput::ok(json!({"exists": false}).to_string()),
                    ("repo", ..) => ToolOutput::ok(json!({"merged": true, "conflicts": []}).to_string()),
                    ("shell", _, Some("pwd")) if !checkouts.contains(&cwd) => {
                        ToolOutput::error(format!("Error: the working directory {cwd} does not exist."))
                    }
                    ("shell", ..) => ToolOutput::ok(format!("/work/{cwd}\n[exit code 0]")),
                    _ => ToolOutput::ok("done"),
                };
                hub.answered(&worker, &exec_id, answer).await;
            }
        });
        sent
    }

    fn calls(sent: &Sent, tool: &str) -> Vec<(String, Value)> {
        let sent = sent.lock().unwrap();
        let of_tool = sent.iter().filter_map(|msg| match msg {
            ControllerMsg::Exec { exec_id, tool: t, input, .. } if t == tool => Some((exec_id.clone(), input.clone())),
            _ => None,
        });
        of_tool.collect()
    }

    async fn until(what: &str, ok: impl AsyncFn() -> bool) {
        let wait = async {
            while !ok().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    /// The supervisor of `ctx`'s run, whose calls go to the workers of its hub.
    fn supervise(ctx: &RunCtx) -> Supervisor {
        let link: Arc<dyn WorkerLink> = Arc::new(HubLink::of_run(ctx));
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(link));
        ctx.hub.attach_supervisor(supervisor.clone());
        supervisor
    }

    struct World {
        kit: Kit,
        hub: Arc<Hub>,
        supervisor: Supervisor,
        /// Two enrolled workers; none is connected.
        workers: [String; 2],
    }

    impl World {
        async fn new() -> Self {
            let kit = Kit::new().await;
            kit.ctx.repos.init("demo").await.unwrap();
            kit.ctx.repos.put_file("demo", None, ("a.md", "a"), "first").await.unwrap().unwrap();
            kit.script.otherwise(|| call_answer(&[("w", "shell", json!({"command": "wait", "timeout_secs": 3600}))]));
            let workers = [enroll_as(&kit.ctx.store, "one").await, enroll_as(&kit.ctx.store, "two").await];
            let (hub, supervisor) = (Arc::clone(&kit.ctx.hub), supervise(&kit.ctx));
            Self { kit, hub, supervisor, workers }
        }

        /// Gives `agent`, which is new, a task on `worker`: the task's id.
        async fn at_work(&self, agent: &str, worker: &str) -> String {
            let (store, run) = (&self.kit.ctx.store, self.kit.ctx.run_id);
            let task = NewTask {
                key: agent.into(),
                cluster: "core".into(),
                title: agent.into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { files: vec![format!("{agent}/**")], ..TaskData::default() },
            };
            let task = store.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0);
            self.kit.add_agent(agent).await;
            let data = TaskData { branch: format!("task/{task}"), ..TaskData::default() };
            assert!(store.dispatch_task(&task, agent, worker, data).await.unwrap());
            task
        }

        async fn agent(&self, agent: &str) -> AgentRow {
            self.kit.ctx.store.agent(agent).await.unwrap().unwrap()
        }

        async fn on(&self, agent: &str) -> String {
            self.agent(agent).await.worker_id.unwrap()
        }

        /// The events that say that agents went on elsewhere.
        async fn news(&self) -> Vec<EventRow> {
            let mut events = self.kit.ctx.store.recent_events(100).await.unwrap();
            events.retain(|e| e.title.contains("elsewhere"));
            events
        }

        async fn end(self) {
            self.kit.ctx.shutdown.cancel();
            self.supervisor.stop_all().await;
        }
    }

    /// Everything a request says, a message each.
    fn said(messages: &[ChatMessage]) -> Vec<String> {
        messages.iter().map(text).collect()
    }

    /// An hour after a host was gone, 15 agents still waited for its three workers, call by call.
    #[tokio::test]
    async fn agents_of_a_worker_that_stays_away_go_on_elsewhere() {
        for pushed in [true, false] {
            let w = World::new().await;
            let [old, new] = w.workers.clone();
            let (at_old, at_new) = (connect(&w.hub, &old), connect(&w.hub, &new));
            let write = json!({"path": "builder-01/a.py", "content": "x"});
            w.kit.script.push(call_answer(&[("c1", "write", write)]));
            let task = w.at_work("builder-01", &old).await;
            w.supervisor.start("builder-01", &task).await.unwrap();
            until("the write", async || !calls(&at_old, "write").is_empty()).await;
            let (write, _) = calls(&at_old, "write").remove(0);
            // Another was about to begin, and a third is held.
            w.at_work("builder-02", &old).await;
            w.at_work("builder-03", &old).await;
            w.kit.ctx.store.set_agent_hold("builder-03", AgentState::Paused, "the owner's word").await.unwrap();
            if pushed {
                let made = std::process::Command::new("git")
                    .arg("-C")
                    .arg(w.kit.ctx.repos.path("demo").unwrap())
                    .args(["update-ref", &format!("refs/heads/task/{task}"), "refs/heads/main"])
                    .status();
                assert!(made.unwrap().success());
            }

            w.hub.drop_connection(&old);
            let sent = at_old.lock().unwrap().len();
            // A restart or a short cut takes less.
            w.hub.free_gone(Limits { away: HOUR, ..AT_ONCE }).await.unwrap();
            assert_eq!((w.on("builder-01").await, w.on("builder-02").await), (old.clone(), old.clone()));
            assert!(w.supervisor.running().contains("builder-01"), "its session goes on");
            assert!(w.news().await.is_empty());

            let asked = w.kit.script.requests();
            w.hub.gone().get_mut(&old).unwrap().since = Instant::now().checked_sub(Duration::from_secs(605)).unwrap();
            w.hub.free_gone(Limits { back: Duration::ZERO, ..LIMITS }).await.unwrap();
            assert_eq!((w.on("builder-01").await, w.on("builder-02").await), (new.clone(), new.clone()));
            let held = w.agent("builder-03").await;
            assert_eq!((held.worker_id.as_deref(), held.state), (Some(old.as_str()), AgentState::Paused));

            // Nothing is asked of the worker that is gone, nor waited for.
            let row = w.kit.ctx.store.exec(&write).await.unwrap().unwrap();
            assert!(!row.is_open() && row.output.unwrap().content.contains("is gone"));
            assert!(w.kit.ctx.store.open_execs(&old).await.unwrap().is_empty());
            assert_eq!(at_old.lock().unwrap().len(), sent);
            let went_on = |r: &&andaime_core::ChatRequest| said(&r.messages).iter().any(|m| m.contains("is gone"));
            until("the session to go on", async || w.kit.script.seen()[asked..].iter().any(|r| went_on(&r))).await;

            // It has its checkout from the branch, and knows what it lost: once, and nothing else.
            let checkout = calls(&at_new, "repo").into_iter().map(|(_, input)| input);
            let checkout = checkout.filter(|i| i["action"] == "checkout" && i["branch"] == format!("task/{task}"));
            assert_eq!(checkout.map(|i| i["base"].clone()).collect::<Vec<_>>(), ["main"]);
            let said = said(&w.kit.script.seen().iter().rfind(went_on).unwrap().messages);
            let told: Vec<&String> = said.iter().filter(|m| m.contains("Your worker is gone")).collect();
            assert_eq!(told.len(), 1, "{said:#?}");
            let at = if pushed { "at the last commit that was pushed to `task/" } else { "starts from `main` again" };
            assert!(told[0].contains(at) && told[0].contains("is lost"), "{}", told[0]);
            assert!(said.iter().any(|m| m.starts_with("Error: the worker that ran this call is gone")), "{said:#?}");
            assert!(!said.iter().any(|m| m.contains("came along")), "nothing did: {said:#?}");

            // One event for the worker, with how many; nothing for each agent, and nothing again.
            w.hub.free_gone(AT_ONCE).await.unwrap();
            let news = w.news().await;
            assert_eq!(news.len(), 1, "{news:?}");
            assert_eq!(news[0].title, format!("Agents of {old} go on elsewhere: it has been away for 10 minutes"));
            assert!(news[0].detail.starts_with("2 agents go on") && news[0].detail.contains("builder-01, builder-02"));
            let events = w.kit.ctx.store.recent_events(100).await.unwrap();
            assert!(!events.iter().any(|e| e.kind == "agent"), "{events:?}");
            // Once the third is let go it does not wait ten minutes more.
            w.kit.ctx.store.set_agent_hold("builder-03", AgentState::Idle, "").await.unwrap();
            w.hub.free_gone(Limits { back: Duration::ZERO, ..LIMITS }).await.unwrap();
            assert_eq!(w.on("builder-03").await, new);
            w.end().await;
        }
    }

    /// Then it is more likely the controller that is cut off.
    #[tokio::test]
    async fn nobody_leaves_a_worker_while_there_is_nowhere_to_go() {
        let w = World::new().await;
        let [old, new] = w.workers.clone();
        let at_old = connect(&w.hub, &old);
        w.kit.script.push(call_answer(&[("c1", "write", json!({"path": "builder-01/a.py", "content": "x"}))]));
        let task = w.at_work("builder-01", &old).await;
        w.supervisor.start("builder-01", &task).await.unwrap();
        until("the write", async || !calls(&at_old, "write").is_empty()).await;
        w.hub.drop_connection(&old);

        let stays = async |why: &str| {
            for _ in 0..2 {
                w.hub.free_gone(Limits { back: HOUR, ..AT_ONCE }).await.unwrap();
            }
            let agent = w.agent("builder-01").await;
            assert_eq!((agent.worker_id.as_deref(), agent.paused_reason.as_str()), (Some(old.as_str()), ""), "{why}");
            assert!(!matches!(agent.state, AgentState::Paused | AgentState::Stopped), "{why}: {}", agent.state);
            assert!(w.supervisor.running().contains("builder-01"), "{why}: its session goes on");
            assert_eq!(w.kit.ctx.store.open_execs(&old).await.unwrap().len(), 1, "{why}: its call waits");
            assert!(w.news().await.is_empty(), "{why}");
        };
        stays("no other worker is connected").await;
        // After a cut of the controller's network the workers come back one by one.
        connect(&w.hub, &new);
        stays("the other one is only just back").await;
        w.hub.free_gone(AT_ONCE).await.unwrap();
        assert_eq!(w.on("builder-01").await, new);
        w.end().await;
    }

    #[tokio::test]
    async fn a_worker_that_was_gone_before_the_controller_started_is_left_as_well() {
        let w = World::new().await;
        let [old, new] = w.workers.clone();
        let at_old = connect(&w.hub, &old);
        w.kit.script.push(call_answer(&[("c1", "write", json!({"path": "builder-01/a.py", "content": "x"}))]));
        let task = w.at_work("builder-01", &old).await;
        w.supervisor.start("builder-01", &task).await.unwrap();
        until("the write", async || !calls(&at_old, "write").is_empty()).await;
        w.kit.ctx.shutdown.cancel();
        w.supervisor.stop_all().await;

        // The next controller has never seen the old worker.
        let shutdown = CancellationToken::new();
        let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
        let hub = Hub::new(w.kit.ctx.store.clone(), ca, Duration::from_secs(30), shutdown.clone());
        let ctx = RunCtx { hub: Arc::clone(&hub), shutdown: shutdown.clone(), ..w.kit.ctx.clone() };
        let supervisor = supervise(&ctx);
        assert_eq!(supervisor.resume_all().await.unwrap(), ["builder-01"]);
        let at_new = connect(&hub, &new);
        let limits = Limits { away: Duration::from_millis(400), ..AT_ONCE };
        hub.free_gone(limits).await.unwrap();
        assert_eq!(w.on("builder-01").await, old, "the time counts from the start");
        tokio::time::sleep(limits.away).await;
        hub.free_gone(limits).await.unwrap();
        assert_eq!(w.on("builder-01").await, new);
        until("its session there", async || !calls(&at_new, "repo").is_empty()).await;
        shutdown.cancel();
        supervisor.stop_all().await;
    }

    #[tokio::test]
    async fn a_worker_that_comes_back_has_nothing_to_do_for_the_agents_that_left() {
        let w = World::new().await;
        let [old, new] = w.workers.clone();
        let (at_old, _at_new) = (connect(&w.hub, &old), connect(&w.hub, &new));
        w.kit.script.push(call_answer(&[("c1", "write", json!({"path": "builder-01/a.py", "content": "x"}))]));
        let task = w.at_work("builder-01", &old).await;
        w.supervisor.start("builder-01", &task).await.unwrap();
        until("the write", async || !calls(&at_old, "write").is_empty()).await;
        let (write, _) = calls(&at_old, "write").remove(0);
        w.hub.drop_connection(&old);
        w.hub.free_gone(AT_ONCE).await.unwrap();
        assert_eq!(w.on("builder-01").await, new);

        // It is back, as a session has it be, and the call it got before still runs there.
        let back = connect(&w.hub, &old);
        let conn = w.hub.conns()[&old].conn_id;
        let left = w.hub.is_back(&old);
        w.hub.cancel_given_up(&old, conn, std::slice::from_ref(&write)).await;
        w.hub.clear_left(&old, left).await;
        w.hub.resend_open(&old, std::slice::from_ref(&write), false).await;
        w.hub.answered(&old, &write, ToolOutput::ok("written")).await;
        until("what it is sent", async || back.lock().unwrap().len() >= 2).await;
        w.hub.free_gone(AT_ONCE).await.unwrap();
        {
            let back = back.lock().unwrap();
            assert!(
                matches!(&back[..], [ControllerMsg::Cancel { exec_id }, ControllerMsg::RemoveSandbox { name }]
                    if *exec_id == write && name == "builder-01"),
                "{back:?}"
            );
        }
        let row = w.kit.ctx.store.exec(&write).await.unwrap().unwrap();
        assert!(row.output.unwrap().content.contains("is gone"), "its late answer changes nothing");
        assert_eq!(w.on("builder-01").await, new, "it stays where it went on");
        assert_eq!(w.news().await.len(), 1);

        // An absence begins anew: the last one does not count.
        w.hub.drop_connection(&old);
        w.at_work("builder-02", &old).await;
        w.hub.free_gone(Limits { away: HOUR, ..AT_ONCE }).await.unwrap();
        assert_eq!(w.on("builder-02").await, old);
        w.end().await;
    }

    #[tokio::test]
    async fn a_worker_that_somebody_sees_to_keeps_its_agents() {
        for what in ["drain", "repair", "update", "roll-out", "doctor"] {
            let w = World::new().await;
            let [old, new] = w.workers.clone();
            connect(&w.hub, &new);
            w.at_work("builder-01", &old).await;
            match what {
                "drain" => assert!(!w.hub.drain(&old, true).await.unwrap(), "it is not connected"),
                "repair" => assert!(w.hub.ensure_repair_operation(&old, "a test").await.unwrap()),
                "roll-out" => w.hub.begins_to_leave(&old),
                kind => {
                    let op = ops::new_op(&old, kind, "", &json!({}), 1, 0);
                    w.kit.ctx.store.put_worker_operation(&old, &op).await.unwrap();
                }
            }
            w.hub.free_gone(AT_ONCE).await.unwrap();
            // A doctor only looks at the folders.
            let on = if what == "doctor" { &new } else { &old };
            assert_eq!(w.on("builder-01").await, *on, "{what}");
            assert_eq!(w.news().await.len(), usize::from(what == "doctor"), "{what}");
            w.end().await;
        }
    }
}
