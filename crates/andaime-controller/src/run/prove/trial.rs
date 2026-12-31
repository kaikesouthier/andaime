//! Types of agents that use a finished product to find one kind of fault in it: somebody who breaks in,
//! somebody who gives it one bad day after the other, somebody who asks whether it is real, somebody who sees it
//! for the first time, somebody who fills it to the brim.
//!
//! - **It is closed off.** The machine checks main out and builds it, as for any test. From then on nothing runs
//!   in that checkout but in its sealed sandbox ([`Sealed`]): no network, no service of the machine's, no way to
//!   the worker. The agent's tools hold that way and no other.
//! - **What does not start there costs no answer of a model.** One try without a word of the agent's comes first.
//! - **A claim is a script** of two steps: the usual way works, and then what must not happen happens. Before
//!   anybody hears of it, the machine runs it twice in a second checkout that the agent never touched.

mod again;
mod hosts;
mod tools;

pub(super) use self::again::{Again, Still, again, tried};
pub(super) use self::tools::kit;
use self::tools::{Host, tools};
use super::round::Site;
use super::script::{KEEP_HOME, Seen};
use super::{Proof, Recipe};
use crate::run::control::{CONTROL_CLUSTER, ended_label, held, stop_when_held};
use crate::run::gate::audit::{AUDIT_TOOLS, Time, bounded};
use crate::run::gate::{GateError, GateExec, Sealed};
use crate::run::journal::{StoreJournal, encode_packet};
use crate::run::repo::{first_line, shell_input};
use crate::run::{ModelRole, RunCtx, RunEvent, run_paused};
use crate::sandbox::WORKDIR;
use andaime_agent::{Ended, PathRules, Priority, Role, Saved, Session, Spec, Ticket, ToolHost, system_prompt};
use andaime_store::{AgentState, NewAgent, ProofResult, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How long one hunt may take, and how much of it is left for its end.
const HUNT: Duration = Duration::from_secs(40 * 60);
const FOR_THE_END: Duration = Duration::from_secs(6 * 60);
const TIME_IS_UP: &str = "[andaime] Your time is nearly over. Begin nothing new: hand over what you have with `show`, \
                          then call `done`.";
/// The most answers of one hunt.
const MAX_TURNS: u32 = 60;
/// The longest script, in characters: it goes into a task.
const MAX_SCRIPT: usize = 6_000;
const MAX_SAYS: usize = 600;
const MAX_WHY: usize = 300;
/// What a build left in its home is kept within this, in seconds.
const HOME_SECS: u32 = 300;
/// The first try, which only asks whether the product comes up.
const COMES_UP: &str = "print('up')";
const SCRIPT: &str = "try.py";
/// So much is told of what a product printed that did not come up, in characters.
const LOG: usize = 1_500;

/// What somebody may do who uses the product.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Hands {
    /// How often it starts the product.
    pub tries: u32,
    /// How long one script may take, in seconds.
    pub secs: u32,
    /// It reads the code.
    pub reads: bool,
    /// It sees the pages, if the product has any.
    pub looks: bool,
}

/// What shows a fault.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Probe {
    /// Who does what, and what comes of it.
    pub says: String,
    /// What has to happen instead.
    pub instead: String,
    /// The words of the brief, or the rule, that say so.
    pub because: String,
    pub script: String,
}

impl Probe {
    fn of(args: &Value) -> Result<Self, String> {
        let text = |key: &str, most: usize| {
            let text = args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default();
            match text.chars().count() {
                0 => Err(format!("`{key}` is missing")),
                n if n > most => Err(format!("`{key}` has {n} characters; at most {most} fit")),
                _ => Ok(text.to_owned()),
            }
        };
        let probe = Self {
            says: text("says", MAX_SAYS)?,
            instead: text("instead", MAX_WHY)?,
            because: text("because", MAX_WHY)?,
            script: text("script", MAX_SCRIPT)?,
        };
        hosts::outside(&probe.script).map_or(Ok(probe), |host| {
            Err(format!(
                "`script` names `{host}`, and whoever mends this runs it where the network is open. Use 127.0.0.1, a \
                 name below `.example`, or 203.0.113.7 for the address of somebody else"
            ))
        })
    }
}

/// The checkouts of one hunt: where the agent tries things out, and where the machine sees for itself.
#[derive(Clone, Copy, Debug)]
pub(super) struct At<'a> {
    pub worker: &'a str,
    pub main: &'a str,
    pub dir: &'a str,
    pub court: &'a str,
    /// How the ids of all its calls begin.
    pub ids: &'a str,
}

/// Who hunts, and for what.
pub(super) struct Hunt<'a> {
    /// The agent's full name.
    pub agent: &'a str,
    pub hands: Hands,
    /// The most findings one task carries.
    pub most: usize,
    /// Its whole first message.
    pub asked: String,
    /// The files it finds in the checkout, by their paths there.
    pub given: BTreeMap<String, String>,
    /// How its pages are shown, if there are any for it to look at.
    pub how: Option<Map<String, Value>>,
}

/// What a hunt brought.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Found {
    /// What the machine saw happen twice.
    pub probes: Vec<Probe>,
    /// How much was claimed.
    pub claims: u32,
    /// What was tried, in the agent's words.
    pub tried: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Held {
    Found(Found),
    /// The product did not come up in the closed copy.
    NotStarted(String),
    /// It ended without a word.
    Nothing(String),
    /// It was cut short by something that has nothing to do with it.
    Later,
}

/// Has `hunt.agent` use what `at.main` holds, and tries what it claims.
///
/// # Errors
/// A call could not be made.
pub(super) async fn hold(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    recipe: &Recipe,
    at: At<'_>,
    hunt: Hunt<'_>,
) -> Result<Held, GateError> {
    let agent = hunt.agent;
    known(ctx, agent).await?;
    let held = Box::pin(hunted(ctx, exec, recipe, at, hunt)).await;
    say(ctx, agent, AgentState::Idle, "").await?;
    match held {
        Err(GateError::WorkerGone(why)) => {
            tracing::info!(%agent, %why, "a hunt begins anew elsewhere");
            Ok(Held::Later)
        }
        held => held,
    }
}

/// Has `agent` stand among the project's agents, where the owner sees and pauses it. One that is held stays so.
pub(super) async fn known(ctx: &RunCtx, agent: &str) -> Result<(), StoreError> {
    let row =
        NewAgent { id: agent.into(), run_id: ctx.run_id, cluster: CONTROL_CLUSTER.into(), role: "specialist".into() };
    ctx.store.upsert_agent(row).await
}

async fn say(ctx: &RunCtx, agent: &str, state: AgentState, doing: &str) -> Result<(), GateError> {
    ctx.store.set_agent_activity(agent, state, doing).await?;
    ctx.emit(RunEvent::Agent { id: agent.to_owned() });
    Ok(())
}

async fn hunted(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    recipe: &Recipe,
    at: At<'_>,
    hunt: Hunt<'_>,
) -> Result<Held, GateError> {
    let agent = hunt.agent;
    say(ctx, agent, AgentState::Tool, "waits for a closed copy of the product").await?;
    let ids = format!("{}.s", at.ids);
    let host = Arc::new(Host {
        exec: Sealed::new(exec),
        worker: at.worker.to_owned(),
        dir: at.dir.to_owned(),
        ids: ids.clone(),
        recipe: recipe.clone(),
        hands: hunt.hands,
        how: hunt.how.clone(),
        most: hunt.most,
        kept: Mutex::default(),
        gone: CancellationToken::new(),
    });
    if let Some(seen) = built(ctx, exec, recipe, (at, at.dir, at.ids), hunt.given.clone()).await? {
        return Ok(Held::Nothing(seen.detail));
    }
    let first = host.run(COMES_UP, &ctx.shutdown).await?;
    if !first.up {
        return Ok(Held::NotStarted(why_not(&first.seen)));
    }
    if stopped(ctx, agent).await {
        return Ok(Held::Later);
    }
    let Some(ended) = session(ctx, &host, &hunt).await? else { return Ok(Held::Later) };
    if ended.is_none() {
        exec.abandon_prefix(at.worker, &ids, "its hunt is over").await?;
    }
    if host.gone.is_cancelled() || stopped(ctx, agent).await {
        return Ok(Held::Later);
    }
    let kept = std::mem::take(&mut *host.kept());
    if kept.tried.is_none() && kept.probes.is_empty() {
        let how = ended.map_or_else(|| "its time was over".to_owned(), |ended| format!("{ended:?}"));
        return Ok(Held::Nothing(how));
    }
    let mut tried = kept.tried.unwrap_or_default();
    let mut probes = kept.probes;
    if !probes.is_empty() {
        say(ctx, agent, AgentState::Tool, "the machine tries what it found").await?;
        let seen = judged(ctx, exec, recipe, at, &probes, hunt.hands.secs).await?;
        for probe in probes.extract_if(.., |probe| !seen.contains(probe)) {
            let _ = write!(tried, "\n- Claimed, and it did not happen again: {}", first_line(&probe.says));
        }
    }
    Ok(Held::Found(Found { probes, claims: kept.claims, tried }))
}

/// Makes the checkout `dir` of main with `given` in it and builds it. That is all that ever runs there in the
/// open, and all of it is the machine's own doing. `Some`: it could not be built.
async fn built(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    recipe: &Recipe,
    (at, dir, ids): (At<'_>, &str, &str),
    given: BTreeMap<String, String>,
) -> Result<Option<Seen>, GateError> {
    let open = Site { exec: exec.as_ref(), cancel: &ctx.shutdown, worker: at.worker, dir, ids };
    open.checkout(&ctx.settings.project, at.main).await?;
    if let Some(seen) = open.build(recipe).await? {
        return Ok(Some(seen));
    }
    if !given.is_empty() {
        open.lay(".", given).await?;
    }
    let (input, timeout) = shell_input(KEEP_HOME, HOME_SECS);
    open.ask("home", "shell", input, timeout).await?;
    Ok(None)
}

/// Why the product did not come up, with the end of what it printed: whoever mends it needs its own words.
fn why_not(seen: &Seen) -> String {
    let log = seen.log.trim();
    let log: String = log.chars().skip(log.chars().count().saturating_sub(LOG)).collect();
    if log.is_empty() { seen.detail.clone() } else { format!("{}\n\n````\n{log}\n````", seen.detail) }
}

/// Whether the owner stopped the agent or the project, or the controller stops.
async fn stopped(ctx: &RunCtx, agent: &str) -> bool {
    ctx.shutdown.is_cancelled() || held(ctx, agent).await || run_paused(ctx).await
}

/// Runs the agent's session. The outer `None`: no model could be asked now. The inner one: it did not come to
/// an end of its own.
async fn session(ctx: &RunCtx, host: &Arc<Host>, hunt: &Hunt<'_>) -> Result<Option<Option<Ended>>, GateError> {
    let Ok(routes) = ctx.models.routes(ModelRole::Audit) else { return Ok(None) };
    let agent = hunt.agent;
    let packet = encode_packet(&hunt.asked).map_err(|e| GateError::Worker(e.to_string()))?;
    let session = ctx.store.start_agent_session(agent, "hunt", None, &packet).await?;
    let spec = Spec {
        agent: agent.to_owned(),
        session,
        role: Role::Specialist,
        system: system_prompt(Role::Specialist, ctx.settings.standards.as_ref()),
        tools: tools(hunt.hands, hunt.how.is_some()),
        parallel: AUDIT_TOOLS.iter().map(|t| (*t).to_owned()).collect::<HashSet<_>>(),
        rules: PathRules::new(Some(WORKDIR.to_owned()), &[]).map_err(|e| GateError::Worker(e.to_string()))?,
        ladder: ctx.settings.ladder,
        compact_at_pct: ctx.settings.compact_at_pct,
        max_turns: MAX_TURNS,
        ticket: Ticket {
            agent: agent.to_owned(),
            what: "tries the product".into(),
            // Nobody waits for what it finds, so it takes its project's turn like a builder on the way to a goal.
            priority: Priority::Path,
            unblocks: 0,
        },
    };
    let time = Time::new(HUNT, FOR_THE_END, TIME_IS_UP);
    let journal = time.over(Arc::new(StoreJournal::new(ctx.clone(), agent, session)));
    let run = Session::new(spec, routes, Arc::clone(host) as Arc<dyn ToolHost>, journal, Saved::new(&hunt.asked));
    let halt = CancellationToken::new();
    let running = bounded(ctx, run, &time, &halt, &host.gone);
    let watching = stop_when_held(ctx.clone(), agent.to_owned(), halt.clone(), ctx.events.subscribe());
    tokio::pin!(running, watching);
    let ended = tokio::select! {
        ended = &mut running => ended,
        // It stops at once, and says so.
        () = &mut watching => running.await,
    };
    ctx.store.end_agent_session(agent, session, ended.as_ref().map_or("stopped", ended_label)).await?;
    Ok(Some(ended))
}

/// Which of `probes` show their fault twice in a checkout of their own. `secs`: how long one may take.
async fn judged(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    recipe: &Recipe,
    at: At<'_>,
    probes: &[Probe],
    secs: u32,
) -> Result<Vec<Probe>, GateError> {
    let (open, ids) = (format!("{}.c", at.ids), format!("{}.c.s", at.ids));
    if let Some(seen) = built(ctx, exec, recipe, (at, at.court, &open), BTreeMap::new()).await? {
        return Err(GateError::Worker(format!("it was built once and not again: {}", seen.detail)));
    }
    let sealed = Sealed::new(exec);
    let site = Site { exec: &sealed, cancel: &ctx.shutdown, worker: at.worker, dir: at.court, ids: &ids };
    let (mut turn, mut kept) = (0, Vec::new());
    for probe in probes {
        let mut holds = true;
        for _ in 0..2 {
            turn += 1;
            let seen = match site.attempt(recipe, ("probe", &proof(&probe.script, secs)), turn).await {
                Ok(tried) => shows(&tried.seen),
                // It said nothing that could be read, so nobody has seen it.
                Err(GateError::Worker(why)) => Err(why),
                Err(error) => return Err(error),
            };
            if let Err(why) = seen {
                tracing::info!(says = %probe.says, %why, "what was found did not happen again");
                holds = false;
                break;
            }
        }
        if holds {
            kept.push(probe.clone());
        }
    }
    Ok(kept)
}

fn proof(script: &str, secs: u32) -> Proof {
    Proof {
        run: format!("python3 \"$PROOF/{SCRIPT}\""),
        files: BTreeMap::from([(SCRIPT.to_owned(), script.to_owned())]),
        secs,
        ..Proof::default()
    }
}

/// Whether a run shows a fault: the usual way worked, and then the product did what it must not. If not, what
/// to say to whoever wrote the script.
fn shows(seen: &Seen) -> Result<(), String> {
    let said = &seen.detail;
    Err(match (seen.result, seen.green) {
        (ProofResult::Wrong, 1) => return Ok(()),
        (ProofResult::Wrong, _) => format!(
            "The first step already failed: {said}\nIt has to show that the usual way works, or nobody knows what the \
             second one shows."
        ),
        (ProofResult::Green, _) => "Both steps passed, so nothing went wrong. The second one raises `Wrong(\"what \
                                    happened\")` where the product does what it must not."
            .to_owned(),
        (ProofResult::NotStarted, _) => format!("The product did not come up this time: {said}"),
        (ProofResult::CouldNotAct, green) => format!("Step {} could not be carried out: {said}", green + 1),
        (ProofResult::Broken, _) => format!("The script broke, which says nothing about the product: {said}"),
        (ProofResult::TimedOut, _) => format!("The build did not end in time, which says nothing yet: {said}"),
    })
}

#[cfg(test)]
#[path = "trial_tests.rs"]
pub(super) mod tests;
