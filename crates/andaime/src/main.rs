//! `andaime`: the controller (`--mode controller`), a worker (`--mode worker`), and admin
//! commands that talk to the local controller's panel API with the owner token.
//!
//! Exit codes: 0 done, 1 failed (or the tool call returned an error), 2 the call is still
//! running when the command stopped waiting.

mod admin;
mod api;
mod bench;
mod check;
mod cli;
mod fake;
mod status;
mod status_view;

use admin::admin;
use andaime_controller::config::{Config, Env, parse_env_file};
use andaime_controller::releases::Releases;
use andaime_release::ReleaseError;
use anyhow::{Context, Result, bail};
use clap::Parser;
use cli::{Cli, Command, DEFAULT_CONFIG, Mode, ReleaseCmd};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tokio_util::sync::CancellationToken;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    let logging = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .try_init();
    if let Err(e) = logging {
        report(&format!("warning: no logging: {e}"));
    }
    andaime_pki::install_default_provider();
    let result = match offline(&cli) {
        Some(done) => done.and_then(|text| output(&text)).map(|()| ExitCode::SUCCESS),
        None => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("starting the async runtime")
            .and_then(|rt| rt.block_on(async_main(cli))),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            report(&format!("error: {e:#}"));
            ExitCode::FAILURE
        }
    }
}

/// Runs a command about releases that only works on files, without the async runtime, and returns
/// what to print; `None` for any other command.
fn offline(cli: &Cli) -> Option<Result<String>> {
    let done = match cli.command.as_ref()? {
        Command::Release(ReleaseCmd::Signing(cmd)) => andaime_release::cli::release(cmd),
        Command::Release(ReleaseCmd::Add { dir }) => match load_config(cli) {
            Ok(cfg) => add_release(&cfg, dir),
            Err(e) => return Some(Err(e)),
        },
        Command::ApplyUpdate(args) => andaime_release::cli::apply_update(args),
        _ => return None,
    };
    // As text: it names its cause already, and a chain of errors would say it twice.
    Some(done.map_err(|e| anyhow::anyhow!("{e}")))
}

fn add_release(cfg: &Config, dir: &Path) -> Result<String, ReleaseError> {
    let (data_dir, key) = (&cfg.controller.data_dir, &cfg.controller.release_key);
    let m = Releases::new(data_dir, key).add(dir)?;
    Ok(format!(
        "Stored andaime {} (build {}, commit {}) for {}. Bring it to the workers from the Fleet page or with \
         `andaime update-workers`.",
        m.version, m.build, m.commit, m.target
    ))
}

/// A line for the person at the terminal, on stderr. Nothing to do if stderr is gone.
fn report(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// Prints the command's result on stdout.
fn output(text: &str) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{text}").and_then(|()| out.flush()).context("writing to stdout")
}

/// The env files' variables: every `--env-file` in order (a later one wins), else `./.env` if
/// it exists.
fn read_env_files(paths: &[PathBuf]) -> Result<HashMap<String, String>> {
    if paths.is_empty() {
        return read_env_file(Path::new(".env"), false);
    }
    let mut vars = HashMap::new();
    for path in paths {
        vars.extend(read_env_file(path, true)?);
    }
    Ok(vars)
}

fn read_env_file(path: &Path, required: bool) -> Result<HashMap<String, String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_env_file(&text).with_context(|| format!("in {}", path.display())),
        Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn load_config(cli: &Cli) -> Result<Config> {
    let default = Path::new(DEFAULT_CONFIG);
    let mut cfg = match &cli.config {
        Some(p) => Config::load(p)?,
        None if default.exists() => Config::load(default)?,
        None => Config::default(),
    };
    if let Some(d) = &cli.data_dir {
        cfg.controller.data_dir.clone_from(d);
    }
    Ok(cfg.validated()?)
}

async fn async_main(cli: Cli) -> Result<ExitCode> {
    match &cli.command {
        Some(Command::FakeProvider(args)) => return fake::run(args).await,
        Some(Command::Bench(args)) => return bench::run(&cli, args).await,
        Some(Command::CheckConfig) => return check::run(&cli),
        Some(cmd) => return admin(&cli, cmd).await,
        None => {}
    }
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let s = shutdown.clone();
        async move {
            wait_for_signal().await;
            tracing::info!("shutting down");
            s.cancel();
        }
    });
    match cli.mode {
        Some(Mode::Controller) => {
            let env = Env::new(read_env_files(&cli.env_file)?);
            andaime_controller::run(load_config(&cli)?, env, shutdown).await?;
        }
        Some(Mode::Worker) => andaime_worker::run(worker_config(&cli)?, shutdown).await?,
        None => bail!("say what to run: --mode controller, --mode worker, or a command (see --help)"),
    }
    Ok(ExitCode::SUCCESS)
}

fn worker_config(cli: &Cli) -> Result<andaime_worker::WorkerConfig> {
    let w = &cli.worker;
    let Some(controller) = w.controller.clone() else { bail!("--controller host:port is required in worker mode") };
    let cores = std::thread::available_parallelism().map_or(2, std::num::NonZero::get);
    Ok(andaime_worker::WorkerConfig {
        controller,
        token: w.token.clone(),
        data_dir: cli.data_dir.clone().unwrap_or_else(|| PathBuf::from("/var/lib/andaime-worker")),
        workspace: w.workspace.clone().unwrap_or_else(|| PathBuf::from("/var/lib/andaime-workspace")),
        name: w.name.clone().unwrap_or_else(andaime_worker::caps::default_name),
        labels: w.labels.clone(),
        slots: w.slots.unwrap_or_else(|| u32::try_from(cores.min(256)).unwrap_or(2)),
        services_port: w.services_port,
    })
}

#[cfg(unix)]
async fn wait_for_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                r = tokio::signal::ctrl_c() => if let Err(e) = r { tracing::warn!(error = %e, "Ctrl-C handler") },
                _ = term.recv() => {}
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "no SIGTERM handler; stopping on Ctrl-C only");
            if let Err(e) = tokio::signal::ctrl_c().await {
                tracing::warn!(error = %e, "Ctrl-C handler");
                std::future::pending::<()>().await;
            }
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_signal() {
    if let Err(e) = tokio::signal::ctrl_c().await {
        tracing::warn!(error = %e, "Ctrl-C handler");
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
