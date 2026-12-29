//! The desk agent's tools: a decision card, a status card, and the end of the pass.

use super::args::{err, id_list, line, optional_line, optional_text};
use super::matters::matter_arg;
use super::options::{Action, CardOption, misleading_message_action};
use super::rules::Triage;
use super::{DETAILS_CHARS, FROM_OVERSEER, LINE_CHARS};
use crate::overview::{RunHealth, status_contradicts_health};
use crate::run::names::DESK;
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::{Caller, ControllerTool, RunCtx};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::{CardKind, CardRow, Matter, NewCard, StoreError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

/// A decision card's question, at most, in words; a status card's headline.
const QUESTION_WORDS: usize = 16;
const HEADLINE_WORDS: usize = 13;
/// An option's label, in words.
const LABEL_WORDS: usize = 4;

/// What one pass's tools check against: the owner's open items, the overseer's open questions,
/// and the cards on the desk.
pub(super) struct Pass {
    /// Open owner items by event id.
    owner: HashMap<i64, Matter>,
    /// Open items of the machine: never covered by a card.
    machine: HashSet<i64>,
    /// The run's cluster ids, the center included.
    clusters: Vec<String>,
    /// The agents of the center, which no card restarts.
    center: [String; 3],
    /// The live run health when the pass started: status cards may not contradict it.
    health: RunHealth,
    state: Mutex<PassState>,
}

struct PassState {
    /// The overseer's questions still open, by card id.
    asks: HashMap<i64, Matter>,
    /// Open cards: id, kind, question or headline (lowercase), covered items.
    open: Vec<(i64, CardKind, String, Vec<i64>)>,
}

impl Pass {
    pub(super) fn new(ctx: &RunCtx, triage: &Triage, cards: &[CardRow], health: &RunHealth) -> Self {
        let asks = cards.iter().filter(|c| c.source == FROM_OVERSEER).map(|c| (c.id, c.matter)).collect();
        let open = cards.iter().map(|c| (c.id, c.kind, c.title.to_lowercase(), c.covers.clone())).collect();
        let mut clusters: Vec<String> = ctx.settings.clusters.iter().map(|c| c.id.clone()).collect();
        clusters.push(CONTROL_CLUSTER.into());
        Self {
            owner: triage.owner_ids(),
            machine: triage.machine.iter().flat_map(|i| i.ids.iter().copied()).collect(),
            clusters,
            center: [ctx.names.desk(), ctx.names.overseer(), ctx.names.planner(1)],
            health: health.clone(),
            state: Mutex::new(PassState { asks, open }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, PassState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeskAct {
    Decision,
    Status,
    Finish,
}

/// The desk's tools, always in the same order (they are part of the cached prefix).
pub(super) fn tools(pass: &Arc<Pass>) -> Vec<Arc<dyn ControllerTool>> {
    [DeskAct::Decision, DeskAct::Status, DeskAct::Finish]
        .into_iter()
        .map(|act| Arc::new(DeskTool { act, pass: Arc::clone(pass) }) as Arc<dyn ControllerTool>)
        .collect()
}

struct DeskTool {
    act: DeskAct,
    pass: Arc<Pass>,
}

impl DeskTool {
    /// Checks what a card covers: only the owner's open items; the machine's never.
    fn covers(&self, args: &Value, matter: Matter) -> Result<Vec<i64>, HostResult> {
        let covers = id_list(args, "covers")?;
        for id in &covers {
            if self.pass.machine.contains(id) {
                return Err(err(format!(
                    "#{id} is the machine's own work: it never becomes a card. The overseer resolves it."
                )));
            }
            match self.pass.owner.get(id) {
                Some(m) if *m == matter => {}
                Some(m) => return Err(err(format!("#{id} is a {m} item, not {matter}: give it its own card."))),
                None => return Err(err(format!("#{id} is not an open owner item."))),
            }
        }
        Ok(covers)
    }

    fn options(&self, args: &Value) -> Result<Vec<CardOption>, HostResult> {
        let list = args.get("options").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        if !(2..=3).contains(&list.len()) {
            return Err(err("give two or three options."));
        }
        let mut out = Vec::with_capacity(list.len());
        for (o, key) in list.iter().zip(["a", "b", "c"]) {
            let label = line(o, "label", 32, LABEL_WORDS)?;
            let consequence = line(o, "consequence", LINE_CHARS, usize::MAX)?;
            let recommended = o.get("recommended").and_then(Value::as_bool).unwrap_or(false);
            let target = || line(o, "target", 64, 1);
            let action = match o.get("action").and_then(Value::as_str).unwrap_or_default() {
                "message_overseer" => {
                    if let Some(verb) = misleading_message_action(&format!("{label} {consequence}")) {
                        return Err(err(format!(
                            "message_overseer only sends the owner's words to the overseer; it cannot `{verb}`. \
                             Use the real action (drain_worker, undrain_worker, repair_worker, doctor_worker, \
                             pause_run, resume_run, pause_cluster or restart_agent) or word the option as a message."
                        )));
                    }
                    Action::MessageOverseer { text: line(o, "message", DETAILS_CHARS, usize::MAX)? }
                }
                "pause_run" => Action::PauseRun,
                "resume_run" => Action::ResumeRun,
                "pause_cluster" => {
                    let cluster = target()?;
                    if !self.pass.clusters.contains(&cluster) {
                        return Err(err(format!("there is no cluster `{cluster}`.")));
                    }
                    Action::PauseCluster { cluster }
                }
                "restart_agent" => {
                    let agent = target()?;
                    if self.pass.center.contains(&agent) {
                        return Err(err(format!("`{agent}` cannot be restarted from the desk.")));
                    }
                    Action::RestartAgent { agent }
                }
                "drain_worker" => {
                    let worker = target()?;
                    let mode = o.get("mode").and_then(Value::as_str).map_or("finish", str::trim);
                    if !matches!(mode, "finish" | "evacuate") {
                        return Err(err("a drain mode is `finish` or `evacuate`."));
                    }
                    Action::DrainWorker { worker, mode: mode.to_owned() }
                }
                "undrain_worker" => Action::UndrainWorker { worker: target()? },
                "repair_worker" => Action::RepairWorker { worker: target()? },
                "doctor_worker" => Action::DoctorWorker { worker: target()? },
                other => {
                    return Err(err(format!(
                        "`{other}` is not an action: use message_overseer, pause_run, resume_run, pause_cluster, \
                         restart_agent, drain_worker, undrain_worker, repair_worker or doctor_worker. Nothing that \
                         spends, deploys, merges or creates accounts."
                    )));
                }
            };
            if out.iter().any(|x: &CardOption| x.label.eq_ignore_ascii_case(&label)) {
                return Err(err(format!("two options are labelled `{label}`.")));
            }
            out.push(CardOption { key: key.into(), label, consequence, recommended, action });
        }
        if out.iter().filter(|o| o.recommended).count() != 1 {
            return Err(err("mark exactly one option as recommended."));
        }
        Ok(out)
    }

    async fn decision(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        let matter = matter_arg(args)?;
        let question = line(args, "question", 120, QUESTION_WORDS)?;
        let options = self.options(args)?;
        for o in &options {
            match &o.action {
                Action::RestartAgent { agent } => match ctx.store.agent(agent).await {
                    Ok(Some(a)) if a.run_id == ctx.run_id => {}
                    Ok(_) => return Err(err(format!("there is no agent `{agent}` in this run."))),
                    Err(e) => return Err(failed(&e)),
                },
                Action::DrainWorker { worker, .. }
                | Action::UndrainWorker { worker }
                | Action::RepairWorker { worker }
                | Action::DoctorWorker { worker } => match ctx.store.worker(worker).await {
                    Ok(Some(w)) if !w.revoked => {}
                    Ok(Some(_)) => return Err(err(format!("worker `{worker}` was revoked and cannot be acted on."))),
                    Ok(None) => return Err(err(format!("there is no worker `{worker}`."))),
                    Err(e) => return Err(failed(&e)),
                },
                Action::Answer
                | Action::MessageOverseer { .. }
                | Action::PauseRun
                | Action::ResumeRun
                | Action::PauseCluster { .. }
                | Action::Outcome { .. } => {}
                Action::Brief { .. } => return Err(err("only the machine asks about the owner's brief.")),
                Action::Look { .. } => return Err(err("only the machine asks how an outcome looks.")),
            }
        }
        let details = optional_text(args, "details", DETAILS_CHARS)?;
        let waiting = optional_line(args, "waiting", LINE_CHARS)?;
        let covers = self.covers(args, matter)?;
        let asks = id_list(args, "asks")?;
        {
            let state = self.pass.state();
            for id in &asks {
                match state.asks.get(id) {
                    Some(m) if *m == matter => {}
                    Some(m) => return Err(err(format!("D-{id} is a {m} question, not {matter}."))),
                    None => return Err(err(format!("D-{id} is not an open question of the overseer."))),
                }
            }
            if covers.is_empty() && asks.is_empty() {
                return Err(err(
                    "a card speaks for open owner items (`covers`) or questions of the overseer (`asks`); with \
                     neither, nothing needs the owner.",
                ));
            }
            let lower = question.to_lowercase();
            if let Some((id, ..)) = state.open.iter().find(|(_, kind, t, _)| *kind == CardKind::Decision && *t == lower)
            {
                return Err(err(format!("D-{id} asks this already.")));
            }
        }
        let options = serde_json::to_value(&options).map_err(|_| err("the options could not be stored."))?;
        let card = NewCard {
            run_id: ctx.run_id,
            kind: CardKind::Decision,
            matter,
            source: DESK.into(),
            title: question.clone(),
            line: String::new(),
            options,
            details,
            waiting,
            covers: covers.clone(),
            asks: asks.clone(),
        };
        let id = ctx.store.add_card(card).await.map_err(|e| failed(&e))?;
        let mut state = self.pass.state();
        for ask in &asks {
            state.asks.remove(ask);
        }
        state.open.retain(|(open, ..)| !asks.contains(open));
        state.open.push((id, CardKind::Decision, question.to_lowercase(), covers));
        Ok(HostResult::ok(format!("D-{id} is on the desk.")))
    }

    async fn status(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        let matter = matter_arg(args)?;
        let headline = line(args, "headline", 90, HEADLINE_WORDS)?;
        let status_line = optional_line(args, "line", LINE_CHARS)?;
        if let Some(why) = status_contradicts_health(&format!("{headline} {status_line}"), &self.pass.health) {
            return Err(err(format!(
                "the live run facts contradict this status card: {why}. Write the live numbers, or write nothing \
                 and let the machine handle it."
            )));
        }
        let covers = self.covers(args, matter)?;
        if covers.is_empty() {
            return Err(err("a status card covers at least one open owner item (`covers`)."));
        }
        // A status card that speaks for items another status card covers replaces it.
        let replaced: Vec<i64> = {
            let state = self.pass.state();
            let lower = headline.to_lowercase();
            if let Some((id, ..)) = state.open.iter().find(|(_, kind, t, _)| *kind == CardKind::Status && *t == lower) {
                return Err(err(format!("D-{id} says this already.")));
            }
            state
                .open
                .iter()
                .filter(|(_, kind, _, c)| *kind == CardKind::Status && c.iter().any(|id| covers.contains(id)))
                .map(|(id, ..)| *id)
                .collect()
        };
        let card = NewCard {
            run_id: ctx.run_id,
            kind: CardKind::Status,
            matter,
            source: DESK.into(),
            title: headline.clone(),
            line: status_line,
            options: json!([]),
            details: String::new(),
            waiting: String::new(),
            covers: covers.clone(),
            asks: Vec::new(),
        };
        let id = ctx.store.add_card(card).await.map_err(|e| failed(&e))?;
        for old in &replaced {
            ctx.store.close_card(*old, &format!("replaced by D-{id}")).await.map_err(|e| failed(&e))?;
        }
        let mut state = self.pass.state();
        state.open.retain(|(open, ..)| !replaced.contains(open));
        state.open.push((id, CardKind::Status, headline.to_lowercase(), covers));
        Ok(HostResult::ok(format!("D-{id} is on the desk.")))
    }
}

fn failed(e: &StoreError) -> HostResult {
    tracing::error!(error = %e, "a desk tool's store call failed");
    err("the controller could not do this now; try again.")
}

fn matter_schema() -> Value {
    let names: Vec<&str> = Matter::ALL.iter().map(|m| m.as_str()).collect();
    json!({"type": "string", "enum": names, "description": "Whose matter: only these reach the owner."})
}

fn ids_schema(what: &str) -> Value {
    json!({"type": "array", "maxItems": 20, "items": {"type": ["integer", "string"]}, "description": what})
}

#[async_trait]
impl ControllerTool for DeskTool {
    fn spec(&self) -> ToolSpec {
        let s = |max: u32, t: &str| json!({"type": "string", "maxLength": max, "description": t});
        let (name, description, parameters) = match self.act {
            DeskAct::Decision => (
                "decision_card",
                "Put one question on the owner's desk, answered with a click.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["matter", "question", "options"],
                    "properties": {
                        "matter": matter_schema(),
                        "question": s(120, "At most 15 words."),
                        "options": {
                            "type": "array", "minItems": 2, "maxItems": 3,
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["label", "consequence", "recommended", "action"],
                                "properties": {
                                    "label": s(32, "One to four words."),
                                    "consequence": s(120, "One line: what follows."),
                                    "recommended": {"type": "boolean"},
                                    "action": {
                                        "type": "string",
                                        "enum": ["message_overseer", "pause_run", "resume_run", "pause_cluster", "restart_agent", "drain_worker", "undrain_worker", "repair_worker", "doctor_worker"],
                                        "description": "message_overseer only sends the owner's words to the overseer; it changes nothing on its own and must not promise a concrete action. Use pause_run, resume_run, pause_cluster, restart_agent, drain_worker (target worker, optional mode finish|evacuate), undrain_worker, repair_worker or doctor_worker for a real action."
                                    },
                                    "message": s(600, "For message_overseer: what the owner tells the overseer."),
                                    "target": s(64, "For pause_cluster, restart_agent or a worker action: the cluster's, agent's or worker's id."),
                                    "mode": {"type": "string", "enum": ["finish", "evacuate"], "description": "For drain_worker: finish lets running calls finish; evacuate also moves agents off first."}
                                }
                            }
                        },
                        "details": s(600, "Folded under the card: what the owner may want to read."),
                        "waiting": s(120, "What waits on the answer; the rest goes on."),
                        "covers": ids_schema("Open owner items (#ids) the card speaks for."),
                        "asks": ids_schema("The overseer's questions (D-ids) this card answers.")
                    }
                }),
            ),
            DeskAct::Status => (
                "status_card",
                "Tell the owner something they should know but need not decide.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["matter", "headline", "covers"],
                    "properties": {
                        "matter": matter_schema(),
                        "headline": s(90, "At most 12 words."),
                        "line": s(120, "At most one short line."),
                        "covers": ids_schema("Open owner items (#ids) the card speaks for.")
                    }
                }),
            ),
            DeskAct::Finish => (
                "finish_desk",
                "End the pass.",
                json!({"type": "object", "additionalProperties": false, "properties": {}}),
            ),
        };
        ToolSpec { name: name.into(), description: description.into(), parameters }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        tracing::info!(agent = %caller.agent, act = ?self.act, "desk tool");
        let done = match self.act {
            DeskAct::Decision => self.decision(ctx, args).await,
            DeskAct::Status => self.status(ctx, args).await,
            DeskAct::Finish => Ok(HostResult::ending("The desk is up to date.")),
        };
        done.unwrap_or_else(|e| e)
    }
}
