//! The owner's say over a project's outcomes: what the finished product must do, how each is
//! proven, how the product is built and started, and which of them count.

use super::handlers::{not_done, path_id, run_ctx};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{Auth, DeskAnswer, ProjectConfigure, RunRead};
use crate::panel::{ApiError, PanelState};
use crate::run::prove::{self, MAX_OUTCOMES, Proof, Recipe, shown::shown, words::ANSWER_CHARS};
use crate::run::{RunCtx, RunEvent};
use andaime_store::{AuditOutcome, OutcomeData, OutcomeState};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

/// Who wrote a proof the owner sends.
const OWNER_WROTE: &str = "owner";

fn bad(why: impl Into<String>) -> ApiError {
    ApiError::BadRequest(why.into())
}

async fn changed(st: &PanelState, ctx: &RunCtx, auth: &AuditActor, action: &str, target: &str, detail: &str) {
    let project = Some(ctx.settings.project.as_str());
    record_audit(st, auth, action, project, target, AuditOutcome::Ok, detail).await;
    ctx.emit(RunEvent::Run);
}

/// The outcomes as the Overview shows them, and which versions of the recipe and proofs hold.
pub(super) async fn outcomes(State(st): State<PanelState>, auth: Auth<RunRead>) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let ctx = run_ctx(&st, &project)?;
    let store = &ctx.store;
    let now = store.proofs_now(&project).await?;
    let version = |of: &str| now.get(of).map(|p| p.version);
    let recipe = version("");
    let mut proofs = serde_json::Map::new();
    for row in store.outcomes(&project).await? {
        let version = version(&row.id);
        proofs.insert(row.id, json!(version));
    }
    let shown = shown(store, &project, ctx.run_id).await?;
    Ok(Json(json!({"recipe": recipe, "proofs": proofs, "outcomes": shown})))
}

/// What the types of agents that look at the finished product found, tried and saw mended.
pub(super) async fn specialists(State(st): State<PanelState>, auth: Auth<RunRead>) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let ctx = run_ctx(&st, &project)?;
    Ok(Json(json!({"types": prove::critic::accounts(&ctx).await?})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OutcomeBody {
    rank: i64,
    data: OutcomeData,
    /// Left out: the outcome keeps the proof it has, or waits for one. Where the words are new, the
    /// proof goes, and the machine writes another.
    #[serde(default)]
    proof: Option<Proof>,
}

/// Adds an outcome or changes its words, its place and its proof.
pub(super) async fn put_outcome(
    State(st): State<PanelState>,
    auth: Auth<ProjectConfigure>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<OutcomeBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such outcome")?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    let all = ctx.store.outcomes(&project).await?;
    let mut beside: BTreeMap<&str, &OutcomeData> = all.iter().map(|o| (o.id.as_str(), &o.data)).collect();
    beside.insert(&id, &b.data);
    let wrong = prove::unfit(&id, &b.data, &beside);
    if !wrong.is_empty() {
        return Err(bad(wrong.join("; ")));
    }
    if all.len() >= MAX_OUTCOMES && !all.iter().any(|o| o.id == id) {
        return Err(bad(format!("a project has at most {MAX_OUTCOMES} outcomes")));
    }
    let recipe = prove::recipe(&ctx).await?.map(|(_, recipe)| recipe);
    if let Some(proof) = &b.proof {
        proof.check(recipe.as_ref()).map_err(|why| bad(format!("the proof cannot be used: {why}")))?;
    }
    let old = all.iter().find(|o| o.id == id);
    let new_words = old.is_some_and(|old| prove::words(&old.data) != prove::words(&b.data));
    let stuck = old.is_some_and(|old| old.state == OutcomeState::Stuck);
    ctx.store.put_outcome(&project, &id, b.rank, b.data).await?;
    if new_words && b.proof.is_none() {
        ctx.store.drop_proof(&project, &id, OWNER_WROTE).await?;
    }
    if new_words && stuck {
        ctx.store.set_outcome_state(&project, &id, OutcomeState::Active, "").await?;
    }
    let version = match &b.proof {
        Some(proof) => {
            let body = serde_json::to_value(proof).map_err(|_| ApiError::Internal)?;
            Some(ctx.store.put_proof(&project, Some(&id), body, OWNER_WROTE).await?)
        }
        None => None,
    };
    let actor = AuditActor::from_principal(&auth.principal);
    changed(&st, &ctx, &actor, "outcome.put", &id, &format!("proof={version:?}")).await;
    Ok(Json(json!({"ok": true, "id": id, "proof": version})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StateBody {
    state: OutcomeState,
    #[serde(default)]
    why: String,
}

/// Says whether the machine works on an outcome: `active`, `waits` for something only the owner
/// has, or `retired`. It becomes `stuck` by itself only.
pub(super) async fn outcome_state(
    State(st): State<PanelState>,
    auth: Auth<ProjectConfigure>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<StateBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such outcome")?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    if b.state == OutcomeState::Stuck {
        return Err(bad("an outcome is stuck when two approaches failed; nobody says so"));
    }
    if !ctx.store.outcomes(&project).await?.iter().any(|o| o.id == id) {
        return Err(ApiError::NotFound("no such outcome"));
    }
    let moved = ctx.store.set_outcome_state(&project, &id, b.state, b.why.trim()).await?;
    let actor = AuditActor::from_principal(&auth.principal);
    changed(&st, &ctx, &actor, "outcome.state", &id, &format!("state={}", b.state)).await;
    Ok(Json(json!({"ok": true, "id": id, "changed": moved})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AnswerBody {
    text: String,
}

/// The owner says what an outcome waited for or is stuck at. It is worked on from now, and whoever plans, builds
/// and audits a piece of it reads the answer.
pub(super) async fn answer_outcome(
    State(st): State<PanelState>,
    auth: Auth<DeskAnswer>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<AnswerBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such outcome")?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    let text = b.text.trim();
    let chars = text.chars().count();
    if chars == 0 || chars > ANSWER_CHARS {
        return Err(bad(format!("an answer has 1 to {ANSWER_CHARS} characters, not {chars}")));
    }
    if !ctx.store.outcomes(&project).await?.iter().any(|o| o.id == id) {
        return Err(ApiError::NotFound("no such outcome"));
    }
    if !ctx.store.answer_outcome(&project, &id, text).await? {
        return Err(ApiError::Conflict("it does not wait for an answer any more".into()));
    }
    prove::owner_decided(&ctx, &id).await?;
    let actor = AuditActor::from_principal(&auth.principal);
    changed(&st, &ctx, &actor, "outcome.answer", &id, &format!("chars={chars}")).await;
    Ok(Json(json!({"ok": true, "id": id})))
}

/// Says how the finished product is built and started.
pub(super) async fn put_recipe(
    State(st): State<PanelState>,
    auth: Auth<ProjectConfigure>,
    Json(recipe): Json<Recipe>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    recipe.check().map_err(|why| bad(format!("the recipe cannot be used: {why}")))?;
    for row in ctx.store.outcomes(&project).await? {
        if let Some((_, proof)) = prove::proof(&ctx, &row.id).await? {
            proof.check(Some(&recipe)).map_err(|why| bad(format!("with the proof of {}: {why}", row.id)))?;
        }
    }
    let body = serde_json::to_value(&recipe).map_err(|_| ApiError::Internal)?;
    let version = ctx.store.put_proof(&project, None, body, OWNER_WROTE).await?;
    let actor = AuditActor::from_principal(&auth.principal);
    changed(&st, &ctx, &actor, "outcome.recipe", &project, &format!("version={version}")).await;
    Ok(Json(json!({"ok": true, "version": version})))
}

/// Has every outcome tried on main now.
pub(super) async fn prove_now(
    State(st): State<PanelState>,
    auth: Auth<ProjectConfigure>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    prove::ask_now(&ctx).await?;
    let actor = AuditActor::from_principal(&auth.principal);
    changed(&st, &ctx, &actor, "outcome.prove", &project, "").await;
    Ok(Json(json!({"ok": true})))
}
