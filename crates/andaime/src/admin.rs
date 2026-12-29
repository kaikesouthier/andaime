//! The commands that ask the controller: tokens, workers, updates, one tool call.

use crate::api::Api;
use crate::cli::{Cli, Command, RepoCmd, TokenCmd, WorkersCmd};
use crate::status::{plain, status_text};
use crate::status_view::StatusView;
use crate::{output, report};
use andaime_controller::hub::{Rollout, RolloutState, WorkerUpdate};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Deserialize)]
struct CreatedToken {
    token: String,
    row: TokenRef,
}

#[derive(Deserialize)]
struct TokenRef {
    id: String,
}

#[derive(Deserialize)]
struct Rekeyed {
    switched: bool,
    fingerprint: String,
}

#[derive(Deserialize)]
struct WorkerList {
    enrolled: Vec<WorkerView>,
    live: Vec<LiveView>,
}

#[derive(Deserialize)]
struct WorkerView {
    id: String,
    name: String,
    state: String,
    address: Option<String>,
    revoked: bool,
    capabilities: Option<CapsView>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct CapsView {
    os: String,
    arch: String,
    cpus: u32,
    memory_mb: u64,
    isolation: String,
}

#[derive(Deserialize)]
struct LiveView {
    id: String,
}

#[derive(Deserialize)]
struct ExecView {
    id: String,
    done_at: Option<i64>,
    duration_ms: Option<u64>,
    output: Option<andaime_core::ToolOutput>,
}

pub(super) async fn admin(cli: &Cli, cmd: &Command) -> Result<ExitCode> {
    use reqwest::Method;
    let api = Api::new(cli)?;
    match cmd {
        Command::FakeProvider(_)
        | Command::Bench(_)
        | Command::CheckConfig
        | Command::Release(_)
        | Command::ApplyUpdate(_) => bail!("not an admin command"),
        Command::UpdateWorkers { worker } => return update_workers(&api, worker.as_deref()).await,
        Command::OwnerToken => output(&api.token)?,
        Command::Token(TokenCmd::Create { uses, ttl_hours, label }) => {
            let body = json!({"uses": uses, "ttl_hours": ttl_hours, "label": label});
            let (_, t): (_, CreatedToken) = api.call(Method::POST, "/api/tokens", Some(body)).await?;
            output(&t.token)?;
            report(&format!(
                "Token {} for {uses} worker(s), expires in {ttl_hours} h. It is shown only now.",
                t.row.id
            ));
        }
        Command::Token(TokenCmd::List) => {
            let (_, v): (_, Value) = api.call(Method::GET, "/api/tokens", None).await?;
            output(&serde_json::to_string_pretty(&v)?)?;
        }
        Command::Token(TokenCmd::Revoke { id }) => {
            let _: (_, Value) = api.call(Method::DELETE, &format!("/api/tokens/{id}"), None).await?;
            report(&format!("Revoked token {id}."));
        }
        Command::Revoke { worker } => {
            let _: (_, Value) = api.call(Method::POST, &format!("/api/workers/{worker}/revoke"), None).await?;
            report(&format!("Revoked worker {worker}; it can no longer connect."));
        }
        Command::Repo(RepoCmd::Import { dir }) => {
            let dir = std::path::absolute(dir).with_context(|| format!("finding {}", dir.display()))?;
            let body = json!({"path": dir.to_string_lossy()});
            let (_, v): (_, Value) = api.call(Method::POST, "/api/repo/import", Some(body)).await?;
            report(&format!(
                "Imported {} into {}: main is {}.",
                dir.display(),
                v.get("project").and_then(Value::as_str).unwrap_or("the project"),
                v.get("commit").and_then(Value::as_str).unwrap_or("?")
            ));
        }
        Command::Workers { cmd: None } => {
            let (_, list): (_, WorkerList) = api.call(Method::GET, "/api/workers", None).await?;
            output(&workers_table(&list))?;
        }
        Command::Workers { cmd: Some(WorkersCmd::Rekey { worker }) } => {
            let (_, r): (_, Rekeyed) = api.call(Method::POST, &format!("/api/workers/{worker}/rekey"), None).await?;
            report(&rekey_message(worker, &r));
            if !r.switched {
                return Ok(ExitCode::from(2));
            }
        }
        Command::Status => {
            let (_, status): (_, StatusView) = api.call(Method::GET, "/api/status", None).await?;
            output(&status_text(&status))?;
        }
        Command::Exec { worker, tool, input, cwd, timeout } => {
            let input: Value = serde_json::from_str(input).context("--input must be JSON")?;
            let body = json!({"tool": tool, "input": input, "cwd": cwd, "timeout_secs": timeout, "wait": true});
            let (_, exec): (_, ExecView) =
                api.call(Method::POST, &format!("/api/workers/{worker}/exec"), Some(body)).await?;
            let (Some(_), Some(out)) = (exec.done_at, exec.output) else {
                report(&format!(
                    "Exec {id} is still running (or the worker is offline); see /api/execs/{id}.",
                    id = exec.id
                ));
                return Ok(ExitCode::from(2));
            };
            output(&out.content)?;
            let how = if out.is_error { "error" } else { "ok" };
            report(&format!("[{tool} on {worker}: {how} in {} ms]", exec.duration_ms.unwrap_or(0)));
            if out.is_error {
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The answer that starts a roll-out, and `GET /api/updates`.
#[derive(Deserialize)]
struct RolloutView {
    rollout: Option<Rollout>,
}

async fn update_workers(api: &Api, worker: Option<&str>) -> Result<ExitCode> {
    use reqwest::Method;
    let body = worker.map_or_else(|| json!({}), |w| json!({"worker": w}));
    let (_, started): (_, RolloutView) = api.call(Method::POST, "/api/updates", Some(body)).await?;
    let mut now = started.rollout.context("the controller did not say what it started")?;
    let id = now.id.clone();
    report(&format!("Andaime {} (build {}) goes to {} worker(s).", now.version, now.build, now.workers.len()));
    let mut before: Option<Rollout> = None;
    loop {
        for line in rollout_news(before.as_ref(), &now) {
            output(&line)?;
        }
        if now.ended_at.is_some() {
            return Ok(if now.state == RolloutState::Done { ExitCode::SUCCESS } else { ExitCode::FAILURE });
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let next = match api.call::<RolloutView>(Method::GET, "/api/updates", None).await {
            Ok((_, view)) => view.rollout.filter(|r| r.id == id),
            Err(e) => {
                report(&format!("error: {e:#}"));
                None
            }
        };
        let Some(next) = next else {
            report("Cannot follow the update any more. The controller goes on with it: see the Fleet page.");
            return Ok(ExitCode::from(2));
        };
        before = Some(std::mem::replace(&mut now, next));
    }
}

/// What to print of a roll-out: each worker whose state or text changed, and how it ended.
fn rollout_news(before: Option<&Rollout>, now: &Rollout) -> Vec<String> {
    let mut lines = Vec::new();
    for (i, w) in now.workers.iter().enumerate() {
        // All of them wait at the start: that says nothing.
        let unchanged = before.map_or(w.state == WorkerUpdate::Waiting, |b| b.workers.get(i) == Some(w));
        if !unchanged {
            lines.push(format!("{}: {}", plain(&w.id), plain(&w.text)));
        }
    }
    match now.state {
        _ if now.ended_at.is_none() => {}
        RolloutState::Failed => lines.push("The update failed. No other worker is updated.".into()),
        RolloutState::Stopped => lines.push("The update was stopped.".into()),
        _ => lines.push("The update is done.".into()),
    }
    lines
}

fn rekey_message(worker: &str, r: &Rekeyed) -> String {
    if r.switched {
        format!(
            "Worker {worker} now uses a new key (certificate {}); its old certificate and key are refused.",
            r.fingerprint
        )
    } else {
        format!(
            "Asked worker {worker} for a new key, but it has not switched yet; its current certificate ({}) \
             still works. The panel's events say when it switches; run this again if it does not.",
            r.fingerprint
        )
    }
}

fn workers_table(list: &WorkerList) -> String {
    use std::fmt::Write as _;
    let mut s = format!("{:<6} {:<20} {:<9} {:<22} CAPABILITIES", "ID", "NAME", "STATE", "ADDRESS");
    for w in &list.enrolled {
        let state = if w.revoked {
            "revoked"
        } else if list.live.iter().any(|l| l.id == w.id) {
            "online"
        } else {
            w.state.as_str()
        };
        let c = w.capabilities.clone().unwrap_or_default();
        let _ = write!(
            s,
            "\n{:<6} {:<20} {:<9} {:<22} {} {} · {} cores · {} MB · {}",
            w.id,
            w.name,
            state,
            w.address.as_deref().unwrap_or(""),
            c.os,
            c.arch,
            c.cpus,
            c.memory_mb,
            c.isolation,
        );
    }
    s
}

#[cfg(test)]
#[path = "admin_tests.rs"]
mod tests;
