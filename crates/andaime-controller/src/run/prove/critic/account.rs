//! What the types of agents did in a project, for the owner: what each claimed, how much of it the machine saw too,
//! and how much of that is gone.

use super::lens::TYPES;
use super::memory::{FAILS, Judged};
use super::remembered;
use crate::run::RunCtx;
use crate::run::control::held;
use crate::run::repo::first_line;
use andaime_store::StoreError;
use serde::Serialize;

/// One type of agents in one project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Account {
    key: &'static str,
    name: &'static str,
    /// What is true when nothing is found.
    good: &'static str,
    /// It uses the product; the others read it.
    uses: bool,
    state: State,
    /// The agent on the Agents page, for those who use the product.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    rounds: u32,
    claims: u32,
    shown: u32,
    gone: u32,
    /// What it tried, in its own words.
    tried: String,
    /// What it named so far, the latest last.
    named: Vec<String>,
    /// What the machine saw and nobody has mended yet.
    open: Vec<String>,
    /// The last task that came of it.
    #[serde(skip_serializing_if = "String::is_empty")]
    task: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    /// Switched off for the whole installation.
    Off,
    /// The owner paused it in this project.
    Paused,
    /// It has not looked yet, or this product has nothing for it.
    Waits,
    /// What it found is being mended.
    Mending,
    /// It looks again once main moved, or finds nothing once more.
    GoesOn,
    /// It looked often enough.
    Done,
    /// It gave up: the product did not come up for it, or it never came to a word.
    Fails,
}

/// The account of every type, in their order.
///
/// # Errors
/// The store failed.
pub(crate) async fn accounts(ctx: &RunCtx) -> Result<Vec<Account>, StoreError> {
    let mut parts = remembered(ctx).await?.parts;
    let mut all = Vec::new();
    for lens in &TYPES {
        let known = parts.remove(&format!("The project {}", lens.key));
        let agent = lens.hands.map(|_| ctx.names.of(lens.key));
        let paused = match &agent {
            Some(agent) => held(ctx, agent).await,
            None => false,
        };
        let open = match known.as_ref().filter(|judged| !judged.task.is_empty()) {
            Some(judged) => ctx.store.task(&judged.task).await?.is_some_and(|task| task.state.is_open()),
            None => false,
        };
        let state = match &known {
            _ if !ctx.settings.critic.has(lens.key) => State::Off,
            _ if paused => State::Paused,
            None => State::Waits,
            Some(_) if open => State::Mending,
            Some(judged) if judged.goes_on(lens.rounds) || !judged.probes.is_empty() => State::GoesOn,
            Some(judged) if judged.fails >= FAILS && !judged.over => State::Fails,
            Some(_) => State::Done,
        };
        let Judged { rounds, claims, shown, gone, tried, named, probes, task, .. } = known.unwrap_or_default();
        all.push(Account {
            key: lens.key,
            name: lens.name,
            good: lens.good,
            uses: lens.hands.is_some(),
            state,
            agent,
            rounds,
            claims,
            shown,
            gone,
            tried,
            named: named.iter().map(|says| first_line(says)).collect(),
            open: probes.iter().map(|probe| first_line(&probe.says)).collect(),
            task,
        });
    }
    Ok(all)
}
