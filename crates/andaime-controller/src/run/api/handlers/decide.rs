//! The owner's answer to a decision card on the desk, and what the chosen option does.

use super::agents::{hold_cluster, restart};
use super::{not_done, path_id, run_ctx, tell_overseer};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{Auth, DeskAnswer, Permission, Principal, authorize};
use crate::panel::{ApiError, PanelState};
use crate::run::desk::{Action, CardOption, FROM_OVERSEER, card_options, stale_why};
use crate::run::overseer;
use crate::run::prove::{words::ANSWER_CHARS, yours};
use crate::run::{RunCtx, RunEvent};
use andaime_store::{AuditOutcome, CardAnswer, CardKind, CardRow, CardState, Level, Matter, NewEvent};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct DecideBody {
    /// The option's key: `a`, `b` or `c`.
    option: String,
    /// The owner's own words, for an option that takes them.
    #[serde(default)]
    text: String,
}

/// The words that came with the answer `option`: there where it takes them, and only there.
fn words_for<'a>(option: &CardOption, text: &'a str) -> Result<&'a str, ApiError> {
    let text = text.trim();
    let chars = text.chars().count();
    match option.action.takes_words() {
        true if (1..=ANSWER_CHARS).contains(&chars) => Ok(text),
        true => Err(ApiError::BadRequest(format!("say what to change in 1 to {ANSWER_CHARS} characters, not {chars}"))),
        false if chars == 0 => Ok(text),
        false => Err(ApiError::BadRequest(format!("the answer `{}` takes no words", option.key))),
    }
}

/// The owner answers a decision card: the choice is recorded, its action done through the same
/// code as the panel's own buttons, the card closed. An answer to a question of the overseer
/// goes back to it as the owner's escalation. A card is answered once (409 after); a card of
/// another run is unknown (404).
pub(in crate::run::api) async fn decide(
    State(st): State<PanelState>,
    auth: Auth<DeskAnswer>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<DecideBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such decision")?;
    let ctx = run_ctx(&st, &project)?;
    let id: i64 = id.trim_start_matches("D-").parse().map_err(|_| ApiError::NotFound("no such decision"))?;
    let card = open_decision(&ctx, id).await?;
    let option = card_options(&card)
        .into_iter()
        .find(|o| o.key == b.option)
        .ok_or_else(|| ApiError::BadRequest(format!("this decision has no option `{}`", b.option)))?;
    let words = words_for(&option, &b.text)?;
    check_permission(&ctx, &auth.principal, &card, &option).await?;
    let role = auth.principal.role_for_project(&ctx.settings.project);
    let decision = Decision { st: &st, ctx: &ctx, by: &auth.principal, role, card, option, words };
    // Read before the claim: a card that is claimed counts as answered, so what it asks for has to follow.
    let mut answered = vec![decision.card.clone()];
    answered.extend(ctx.store.merged_cards(id).await?);
    decision.claim().await?;
    let told = decision.carry_out().await?;
    decision.tell_overseer(&answered, told);
    decision.record().await?;
    ctx.emit(RunEvent::Desk);
    Ok(Json(json!({"ok": true, "id": id, "option": decision.option.key})))
}

/// The card `id` of this run, if it asks something that nobody has answered and the run still
/// offers it. A card left open on a run that is no longer active is taken off the desk here.
async fn open_decision(ctx: &RunCtx, id: i64) -> Result<CardRow, ApiError> {
    let card =
        ctx.store.card(id).await?.filter(|c| c.run_id == ctx.run_id).ok_or(ApiError::NotFound("no such decision"))?;
    if card.kind != CardKind::Decision {
        return Err(ApiError::BadRequest("this card asks nothing".into()));
    }
    match card.state {
        CardState::Open => {}
        CardState::Answered => return Err(ApiError::Conflict("this decision is already answered".into())),
        CardState::Merged => return Err(ApiError::Conflict("this decision was merged into another one".into())),
        CardState::Closed => return Err(ApiError::Conflict(closed_message(&card.closed_why))),
    }
    if let Some(run) = ctx.store.run_by_id(ctx.run_id).await?
        && let Some(why) = stale_why(&card, &run)
    {
        ctx.store.close_card(card.id, why).await?;
        ctx.emit(RunEvent::Desk);
        return Err(ApiError::Conflict(closed_message(why)));
    }
    Ok(card)
}

/// Why a closed card is not answered.
fn closed_message(why: &str) -> String {
    if why.is_empty() { "this decision is closed".into() } else { format!("this decision is closed: {why}") }
}

/// The action the chosen option performs needs its own permission too, so an answer cannot
/// bypass a permission through a card; spend cards also need spend approval.
async fn check_permission(
    ctx: &RunCtx,
    principal: &Principal,
    card: &CardRow,
    option: &CardOption,
) -> Result<(), ApiError> {
    let project = Some(ctx.settings.project.as_str());
    if card.matter == Matter::Spend {
        authorize(principal, Permission::ProjectSpendApprove, project)?;
    }
    if let Some(needed) = permission_for(ctx, &option.action).await {
        authorize(principal, needed, project)?;
    }
    Ok(())
}

/// What somebody must be allowed to do for `action`, besides answering cards.
async fn permission_for(ctx: &RunCtx, action: &Action) -> Option<Permission> {
    match action {
        Action::PauseRun => Some(Permission::RunPause),
        Action::ResumeRun => Some(Permission::RunResume),
        Action::PauseCluster { .. } => Some(Permission::ClusterPause),
        Action::RestartAgent { .. } => Some(Permission::AgentRestart),
        Action::DrainWorker { .. }
        | Action::UndrainWorker { .. }
        | Action::RepairWorker { .. }
        | Action::DoctorWorker { .. } => Some(Permission::SystemFleetManage),
        // In a done project what is to be changed takes a new run.
        Action::Look { good: false, .. } if not_done(ctx).await.is_err() => Some(Permission::RunNew),
        Action::Outcome { .. } | Action::Look { .. } => Some(Permission::TaskPriority),
        Action::Brief { .. } => Some(Permission::ProjectConfigure),
        Action::Answer | Action::MessageOverseer { .. } => None,
    }
}

/// What somebody decided: the option of a card that they chose.
struct Decision<'a> {
    st: &'a PanelState,
    ctx: &'a RunCtx,
    by: &'a Principal,
    /// Their role in the project.
    role: String,
    card: CardRow,
    option: CardOption,
    /// Their own words, where the option takes them.
    words: &'a str,
}

impl Decision<'_> {
    /// Claims the card, before anything is done: of two answers at once, one wins. The attribution is written in the
    /// claim.
    async fn claim(&self) -> Result<(), ApiError> {
        let answer = CardAnswer {
            option: &self.option.key,
            answered_by: Some(&self.by.user_id),
            answered_by_name: &self.by.display_name,
            answered_role: &self.role,
            answered_via: self.by.via.as_str(),
        };
        if !self.ctx.store.answer_card_as(self.card.id, answer).await? {
            self.audit(AuditOutcome::Denied, "already answered").await;
            return Err(ApiError::Conflict("this decision is already answered".into()));
        }
        Ok(())
    }

    /// Does what the option does; returns the owner's words for the overseer, if any. When it fails, the card is open
    /// again, unless its run stopped offering it meanwhile: then it leaves the desk with why.
    async fn carry_out(&self) -> Result<Option<String>, ApiError> {
        let Self { ctx, card, option, .. } = self;
        match act(self.st, ctx, option, self.words).await {
            Ok(told) => {
                let detail = format!("option={} matter={} consequence={}", option.key, card.matter, option.consequence);
                self.audit(AuditOutcome::Ok, &detail).await;
                Ok(told)
            }
            Err(e) => {
                let run = ctx.store.run_by_id(ctx.run_id).await?;
                let stale = run.as_ref().and_then(|run| stale_why(card, run));
                ctx.store.reopen_card(card.id).await?;
                let error = if let Some(why) = stale {
                    ctx.store.close_card(card.id, why).await?;
                    ctx.emit(RunEvent::Desk);
                    ApiError::Conflict(closed_message(why))
                } else {
                    e
                };
                self.audit(AuditOutcome::Failed, &format!("option={}", option.key)).await;
                Err(error)
            }
        }
    }

    async fn audit(&self, outcome: AuditOutcome, detail: &str) {
        let actor = AuditActor::from_principal(self.by);
        let (project, target) = (self.ctx.settings.project.as_str(), format!("D-{}", self.card.id));
        record_audit(self.st, &actor, "desk.answer", Some(project), &target, outcome, detail).await;
    }

    /// What the overseer hears, in one escalation: the answers to its questions among the cards `answered`, then the
    /// owner's words, `told`, so one review reads them together.
    fn tell_overseer(&self, answered: &[CardRow], told: Option<String>) {
        let Self { by, role, card, option, .. } = self;
        let mut answers: Vec<String> =
            answered.iter().filter(|c| c.source == FROM_OVERSEER).map(|q| answer_line(q, card, option)).collect();
        if let Some(text) = told {
            answers.push(format!("On D-{}: {text}", card.id));
        }
        if !answers.is_empty() {
            let label = if by.is_system_owner() {
                "The owner answers:".to_owned()
            } else {
                format!("{} ({role}) answers:", by.display_name)
            };
            tell_overseer(self.ctx, format!("{label} {}", answers.join(" ")));
        }
    }

    /// Records the decision for the panel.
    async fn record(&self) -> Result<(), ApiError> {
        let Self { by, role, card, option, words, .. } = self;
        let title = if by.is_system_owner() {
            format!("Owner decided: {} → {}", card.title, option.label)
        } else {
            format!("{} ({role}) decided: {} → {}", by.display_name, card.title, option.label)
        };
        let event = NewEvent {
            level: Level::Info,
            kind: "desk",
            subject: format!("D-{}", card.id),
            title,
            detail: if words.is_empty() { option.consequence.clone() } else { (*words).to_owned() },
            link: "overview",
        };
        self.ctx.store.add_event(event).await?;
        Ok(())
    }
}

/// The overseer's own question `asked`, answered through the desk's `card` with `picked`.
fn answer_line(asked: &CardRow, card: &CardRow, picked: &CardOption) -> String {
    if asked.id == card.id {
        return overseer::answer_line(asked, picked);
    }
    // The desk merged the question into its own card: the owner's choice, in the card's words.
    format!(
        "Answer to D-{} \"{}\": \"{}\" ({}), on the desk as \"{}\".",
        asked.id, asked.title, picked.label, picked.consequence, card.title
    )
}

/// Does what the owner's choice does; returns the owner's words for the overseer, if any.
async fn act(st: &PanelState, ctx: &RunCtx, option: &CardOption, said: &str) -> Result<Option<String>, ApiError> {
    match &option.action {
        // The answer itself goes back to the overseer.
        Action::Answer => not_done(ctx).await.map(|()| None),
        Action::MessageOverseer { text } => not_done(ctx).await.map(|()| Some(text.clone())),
        Action::Outcome { id, go } => {
            if *go {
                not_done(ctx).await?;
                let (project, active) = (&ctx.settings.project, andaime_store::OutcomeState::Active);
                ctx.store.set_outcome_state(project, id, active, "").await?;
                ctx.emit(RunEvent::Run);
            }
            Ok(None)
        }
        Action::Brief { say } => {
            not_done(ctx).await?;
            Ok(crate::run::prove::look::said(ctx, say).await.map(|()| None)?)
        }
        Action::Look { id, good } => {
            let kept = if *good { yours::good(ctx, id).await } else { Ok(yours::change(ctx, id, said).await?) };
            let kept = kept.map_err(|error| {
                tracing::error!(outcome = %id, %error, "could not keep what the owner said of an outcome");
                ApiError::Internal
            })?;
            if !kept {
                return Err(ApiError::Conflict("this is not asked for any more".into()));
            }
            if !good && not_done(ctx).await.is_err() {
                let (projects, project) = (st.projects.clone(), ctx.settings.project.clone());
                crate::panel::to_its_end(async move { projects.run_new(&project).await }).await?;
            }
            Ok(None)
        }
        Action::PauseRun => {
            not_done(ctx).await?;
            Ok(crate::panel::set_run_paused(st, &ctx.settings.project, true).await.map(|()| None)?)
        }
        Action::ResumeRun => {
            not_done(ctx).await?;
            Ok(crate::panel::set_run_paused(st, &ctx.settings.project, false).await.map(|()| None)?)
        }
        Action::PauseCluster { cluster } => hold_cluster(st, ctx, cluster, true).await.map(|()| None),
        Action::RestartAgent { agent } => restart(st, ctx, agent).await.map(|()| None),
        Action::DrainWorker { worker, mode } => {
            let op = st
                .hub
                .request_worker_operation(worker, "drain", json!({"mode": mode}))
                .await
                .map_err(worker_op_error)?;
            let op_id = op.get("id").and_then(Value::as_str).unwrap_or("?");
            tracing::info!(worker = %worker, mode = %mode, op = %op_id, "owner desk requested a worker drain");
            Ok(None)
        }
        Action::UndrainWorker { worker } => {
            st.hub.verified_undrain(worker).await.map_err(worker_op_error)?;
            tracing::info!(worker = %worker, "owner desk verified and undrained a worker");
            Ok(None)
        }
        Action::RepairWorker { worker } => {
            let op = st
                .hub
                .request_worker_operation(worker, "repair", json!({"reason": "owner desk"}))
                .await
                .map_err(worker_op_error)?;
            let op_id = op.get("id").and_then(Value::as_str).unwrap_or("?");
            tracing::info!(worker = %worker, op = %op_id, "owner desk requested a worker repair");
            Ok(None)
        }
        Action::DoctorWorker { worker } => {
            st.hub.worker_doctor(worker).await.map_err(worker_op_error)?;
            tracing::info!(worker = %worker, "owner desk ran the worker doctor");
            Ok(None)
        }
    }
}

fn worker_op_error(e: crate::hub::WorkerOpError) -> ApiError {
    match e {
        crate::hub::WorkerOpError::NoSuchWorker(_) => ApiError::NotFound("no such worker"),
        crate::hub::WorkerOpError::Revoked(_) => ApiError::BadRequest("this worker was revoked".into()),
        crate::hub::WorkerOpError::NotConnected(_) => ApiError::Conflict("the worker is not connected".into()),
        crate::hub::WorkerOpError::Failed(message) => ApiError::Conflict(message),
        e @ crate::hub::WorkerOpError::Restarting(_) => ApiError::Conflict(e.to_string()),
        crate::hub::WorkerOpError::Store(e) => ApiError::from(e),
    }
}
