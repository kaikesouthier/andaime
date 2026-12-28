//! `andaime`: the controller (`--mode controller`), a worker (`--mode worker`), and admin
//! commands that talk to the local controller's panel API with the owner token.
//!
//! Exit codes: 0 done, 1 failed (or the tool call returned an error), 2 the call is still
//! running when the command stopped waiting.

use andaime_controller::config::{Config, Env, parse_env_file};
use andaime_controller::hub::{Rollout, RolloutState, WorkerUpdate};
use andaime_controller::releases::Releases;
use andaime_controller::run::budget::low_balance_title;
use andaime_release::ReleaseError;
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

mod bench;
mod check;
mod fake;

const DEFAULT_CONFIG: &str = "/etc/andaime/andaime.toml";

#[derive(Parser)]
#[command(name = "andaime", version = andaime_release::version_line(), about = "A long-running multi-agent coding machine.")]
struct Cli {
    /// Run the controller or a worker. Without a command, `--mode` is required.
    #[arg(long, value_enum, global = true)]
    mode: Option<Mode>,
    /// The controller's settings (andaime.toml). Admin commands read it to find the data dir
    /// and the panel port.
    #[arg(long, env = "ANDAIME_CONFIG", global = true)]
    config: Option<PathBuf>,
    /// State directory: overrides the config's `controller.data_dir`; for a worker, its
    /// identity and journal.
    #[arg(long, env = "ANDAIME_DATA_DIR", global = true)]
    data_dir: Option<PathBuf>,
    /// `NAME=value` lines the config's `*_env` settings may name (API keys). May be given more
    /// than once; a later file wins. Default: `./.env` if it exists. Read by the controller only.
    #[arg(long, env = "ANDAIME_ENV_FILE", global = true)]
    env_file: Vec<PathBuf>,
    #[command(flatten)]
    worker: WorkerArgs,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    Controller,
    Worker,
}

#[derive(Args)]
struct WorkerArgs {
    /// Worker mode: the controller's worker port, `host[:port]` (default port 7301).
    #[arg(long, env = "ANDAIME_CONTROLLER")]
    controller: Option<String>,
    /// Worker mode: an enrollment token, needed only for the first start.
    #[arg(long, env = "ANDAIME_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Worker mode: where tool calls run.
    #[arg(long, env = "ANDAIME_WORKSPACE")]
    workspace: Option<PathBuf>,
    /// Worker mode: a name for the panel (default: the host name).
    #[arg(long)]
    name: Option<String>,
    /// Worker mode: labels the scheduler can match (repeatable).
    #[arg(long = "label")]
    labels: Vec<String>,
    /// Worker mode: how many tool calls run at once (default: the number of cores).
    #[arg(long)]
    slots: Option<u32>,
    /// Worker mode: the port of the relay for services with a hidden key. It listens only for this
    /// machine and the containers on it, and only once a project has such a service.
    #[arg(long, env = "ANDAIME_SERVICES_PORT", default_value_t = andaime_worker::services::DEFAULT_PORT)]
    services_port: u16,
}

#[derive(Subcommand)]
enum Command {
    /// Enrollment tokens for workers.
    #[command(subcommand)]
    Token(TokenCmd),
    /// List enrolled and connected workers, or act on one.
    Workers {
        #[command(subcommand)]
        cmd: Option<WorkersCmd>,
    },
    /// Revoke a worker: its certificate is refused from now on.
    Revoke { worker: String },
    /// Signed releases for the workers. The owner makes the key and signs on their own computer;
    /// `add` runs on the controller.
    #[command(subcommand)]
    Release(ReleaseCmd),
    /// Bring the newest stored release to the workers, to one first and then to several at a time,
    /// and follow it to its end. The first failure stops it; the controller goes on without this
    /// command.
    UpdateWorkers {
        /// Only this worker.
        #[arg(long)]
        worker: Option<String>,
    },
    /// Install the release this worker has staged, if the owner signed it. Run as root by
    /// `andaime-update.service`.
    ApplyUpdate(andaime_release::cli::ApplyArgs),
    /// Run one tool call on a worker and print its output.
    Exec {
        #[arg(long)]
        worker: String,
        #[arg(long)]
        tool: String,
        /// The tool's input as a JSON object.
        #[arg(long, default_value = "{}")]
        input: String,
        /// Working directory on the worker (default: its workspace).
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long, default_value_t = 120)]
        timeout: u32,
    },
    /// Print the owner token, for signing in to the panel.
    OwnerToken,
    /// The run now: its phase, tasks and agents by state, the merge gate's line, today's spend
    /// of each paid provider, and today's usage per role.
    Status,
    /// The project's repository on the controller.
    #[command(subcommand)]
    Repo(RepoCmd),
    /// Check the configuration and the env files as the controller reads them when it starts:
    /// prints `ok`, or what is wrong. Names the variables that are not set. Touches nothing, so
    /// run it before you restart the controller.
    CheckConfig,
    /// Serve a scripted, OpenAI-compatible fake model provider, for tests and chaos runs.
    FakeProvider(fake::FakeArgs),
    /// Measure the model providers in andaime.toml: first token, tokens per second, start
    /// rate, streams at once, retry-after and bad replies, per model.
    Bench(bench::BenchArgs),
}

#[derive(Subcommand)]
enum ReleaseCmd {
    #[command(flatten)]
    Signing(andaime_release::cli::ReleaseCmd),
    /// Store a signed release on this controller, for its workers. Run it as the controller's user,
    /// with the owner's public key in place (`controller.release_key`).
    Add {
        /// The release's folder, as `sign` wrote it.
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum WorkersCmd {
    /// Give a worker a new key and certificate now, as when its key may have been exposed. The
    /// worker must be connected; once it uses the new certificate, the old one is refused.
    Rekey { worker: String },
}

#[derive(Subcommand)]
enum RepoCmd {
    /// Put a git checkout's current commit on the project's empty main. The checkout must be on
    /// the controller's machine and readable by the controller.
    Import {
        /// The checkout's folder.
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Create a token. It is printed once; only its hash is kept.
    Create {
        /// How many workers may enroll with it.
        #[arg(long, default_value_t = 1)]
        uses: u32,
        /// Hours until it expires.
        #[arg(long, default_value_t = 24.0)]
        ttl_hours: f64,
        #[arg(long, default_value = "")]
        label: String,
    },
    List,
    Revoke {
        id: String,
    },
}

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

/// The local controller's panel API, signed in with the owner token.
struct Api {
    http: reqwest::Client,
    base: String,
    token: String,
}

/// Where the CLI reaches the panel: its listen address, or loopback when it listens on all.
fn dial_addr(listen: std::net::SocketAddr) -> std::net::SocketAddr {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let ip = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    std::net::SocketAddr::new(ip, listen.port())
}

#[derive(Deserialize)]
struct ApiErrorBody {
    error: String,
}

impl Api {
    fn new(cli: &Cli) -> Result<Self> {
        let cfg = load_config(cli)?;
        let dir = &cfg.controller.data_dir;
        let token_file = dir.join(andaime_controller::OWNER_TOKEN_FILE);
        let token = std::fs::read_to_string(&token_file)
            .with_context(|| format!("reading {} (run this on the controller, as its user)", token_file.display()))?
            .trim()
            .to_owned();
        let addr = dial_addr(cfg.controller.panel_listen);
        let mut http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(600));
        let base = if cfg.controller.panel_tls {
            let ca_file = dir.join(andaime_controller::PKI_DIR).join("ca.pem");
            let ca = std::fs::read(&ca_file).with_context(|| format!("reading {}", ca_file.display()))?;
            http = http.tls_certs_only([reqwest::Certificate::from_pem(&ca)?]);
            format!("https://{addr}")
        } else {
            format!("http://{addr}")
        };
        Ok(Self { http: http.build()?, base, token })
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(reqwest::StatusCode, T)> {
        let mut req = self.http.request(method, format!("{}{path}", self.base)).bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.with_context(|| format!("calling the controller at {}", self.base))?;
        let status = resp.status();
        let bytes = resp.bytes().await.context("reading the controller's answer")?;
        if !status.is_success() {
            let message =
                serde_json::from_slice::<ApiErrorBody>(&bytes).map_or_else(|_| "request failed".into(), |b| b.error);
            bail!("{status}: {message}");
        }
        let value = serde_json::from_slice(&bytes).context("the controller's answer")?;
        Ok((status, value))
    }
}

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

async fn admin(cli: &Cli, cmd: &Command) -> Result<ExitCode> {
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

/// `GET /api/status`.
#[derive(Deserialize)]
struct StatusView {
    project: String,
    configured: bool,
    run: Option<RunView>,
    #[serde(default)]
    tasks: BTreeMap<String, u32>,
    #[serde(default)]
    agents: BTreeMap<String, u32>,
    #[serde(default)]
    gate: Vec<GateLineView>,
    /// Absent from older controllers.
    #[serde(default)]
    health: HealthView,
    #[serde(default)]
    spend: Vec<SpendView>,
    /// Left out by a controller with no usage today, or one from before roles were counted.
    #[serde(default)]
    usage_by_role: Vec<RoleUsageView>,
}

/// The derived run health as `/api/status` sends it.
#[derive(Deserialize, Default)]
struct HealthView {
    /// `ok`, `constrained`, `warn` or `bad`; empty from an older controller.
    #[serde(default)]
    overall: String,
    #[serde(default)]
    issues: Vec<HealthIssueView>,
    #[serde(default)]
    gate: GateStatsView,
    #[serde(default)]
    agents: AgentStatsView,
    #[serde(default)]
    work: WorkStatsView,
}

#[derive(Deserialize, Default)]
struct HealthIssueView {
    #[serde(default)]
    severity: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    detail: String,
    /// The root cause in one phrase; absent from older controllers.
    #[serde(default)]
    cause: String,
    /// The safe automatic and/or owner-confirmed remediation; absent from older controllers.
    #[serde(default)]
    remediation: Option<RemediationView>,
}

#[derive(Deserialize)]
struct RemediationView {
    #[serde(default)]
    id: String,
    #[serde(default)]
    automatic: Option<String>,
    #[serde(default)]
    owner: Option<String>,
}

impl RemediationView {
    /// A one-line label that keeps automatic and owner-confirmed actions apart.
    fn line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(auto) = &self.automatic {
            parts.push(format!("automatic: {}", plain(auto)));
        }
        if let Some(owner) = &self.owner {
            parts.push(format!("owner: {}", plain(owner)));
        }
        if parts.is_empty() {
            return None;
        }
        let id = plain(&self.id);
        Some(if id.is_empty() { parts.join("; ") } else { format!("[{id}] {}", parts.join("; ")) })
    }
}

#[derive(Deserialize, Default)]
struct GateStatsView {
    #[serde(default)]
    queued: u32,
    #[serde(default)]
    checking: u32,
    #[serde(default)]
    active_attempts: u32,
    #[serde(default)]
    cap: u32,
    /// Effective cap `min(cap, eligible workers)`; 0 from older controllers.
    #[serde(default)]
    cap_effective: u32,
    #[serde(default)]
    oldest_wait_ms: i64,
    #[serde(default)]
    merged_today: u32,
    #[serde(default)]
    sent_back_today: u32,
    #[serde(default)]
    merges_15m: u32,
    #[serde(default)]
    send_backs_15m: u32,
    #[serde(default)]
    supersedes_15m: u32,
    #[serde(default)]
    stalled: bool,
}

#[derive(Deserialize, Default)]
struct AgentStatsView {
    #[serde(default)]
    total: u32,
    #[serde(default)]
    idle: u32,
    #[serde(default)]
    stopped: u32,
    #[serde(default)]
    stale_working: u32,
    #[serde(default)]
    idle_with_task: u32,
    #[serde(default)]
    orphaned_running: u32,
    #[serde(default)]
    ghost_working: u32,
}

#[derive(Deserialize, Default)]
struct WorkStatsView {
    #[serde(default)]
    open_tasks: u32,
    #[serde(default)]
    ready: u32,
    #[serde(default)]
    running: u32,
    #[serde(default)]
    gate: u32,
    #[serde(default)]
    sent_back: u32,
}

#[derive(Deserialize)]
struct RunView {
    id: i64,
    phase: String,
    paused: bool,
    #[serde(default)]
    done_at: Option<i64>,
    #[serde(default)]
    done_commit: Option<String>,
    #[serde(default)]
    done_summary: Option<String>,
}

#[derive(Deserialize)]
struct GateLineView {
    task: String,
    title: String,
    state: String,
    /// When it entered the gate (or started checking).
    #[serde(default)]
    since: i64,
    /// How long it has waited as of the controller's snapshot; absent from older controllers.
    #[serde(default)]
    age_ms: Option<i64>,
}

#[derive(Deserialize)]
struct SpendView {
    provider: String,
    dollars: f64,
    target: f64,
    cap: f64,
    /// The account's balance: shared with other users, never Andaime's spend.
    balance: Option<f64>,
    /// Below this balance the status warns; left out when the alarm is off.
    #[serde(default)]
    balance_floor: Option<f64>,
    /// `normal`, `warn` or `capped`.
    state: String,
}

/// One role's tokens today (UTC).
#[derive(Deserialize)]
struct RoleUsageView {
    role: String,
    requests: u64,
    input: u64,
    cached: u64,
    output: u64,
    /// `None` when none of the role's providers has prices.
    dollars: Option<f64>,
}

/// A token count to a tenth of its largest unit: `949`, `1.0k`, `182.0k`, `41.2M`, `1.3B`.
fn tokens(n: u64) -> String {
    for (unit, suffix) in [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "k")] {
        // Rounded to a tenth of the unit; the largest unit it reaches one of.
        let tenths = n.saturating_add(unit / 20) / (unit / 10);
        if tenths >= 10 {
            return format!("{}.{}{suffix}", tenths / 10, tenths % 10);
        }
    }
    n.to_string()
}

/// `cached` as a whole percentage of `input`; `-` when there was no input.
fn cached_pct(cached: u64, input: u64) -> String {
    if input == 0 {
        return "-".to_owned();
    }
    let pct = (u128::from(cached.min(input)) * 100 + u128::from(input) / 2) / u128::from(input);
    format!("{pct}%")
}

/// The usage table of `andaime status`: one line per role, then their total when there are
/// several. Dollars count only the providers with prices: `-` when none of them has any.
fn usage_table(rows: &[RoleUsageView]) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("\nUsage:  today (UTC), by role");
    let _ = write!(
        out,
        "\n  {:<12} {:>8} {:>8} {:>6} {:>8} {:>8}",
        "role", "requests", "input", "cached", "output", "dollars"
    );
    for r in rows {
        usage_line(&mut out, r);
    }
    if rows.len() > 1 {
        let sum = |f: fn(&RoleUsageView) -> u64| rows.iter().map(f).fold(0u64, u64::saturating_add);
        let total = RoleUsageView {
            role: "total".to_owned(),
            requests: sum(|r| r.requests),
            input: sum(|r| r.input),
            cached: sum(|r| r.cached),
            output: sum(|r| r.output),
            dollars: rows.iter().filter_map(|r| r.dollars).reduce(|a, b| a + b),
        };
        usage_line(&mut out, &total);
    }
    out
}

fn usage_line(out: &mut String, r: &RoleUsageView) {
    use std::fmt::Write as _;
    let dollars = r.dollars.map_or_else(|| "-".to_owned(), |d| format!("${d:.2}"));
    let _ = write!(
        out,
        "\n  {:<12} {:>8} {:>8} {:>6} {:>8} {dollars:>8}",
        plain(&r.role),
        r.requests,
        tokens(r.input),
        cached_pct(r.cached, r.input),
        tokens(r.output)
    );
}

/// Text from the controller as one line of plain text: line breaks become spaces and other
/// control characters are left out. Task titles come from a model that reads the repository;
/// printed raw, an escape sequence could clear the screen or retitle the window, and a line
/// break could print a line that looks like the controller's own.
fn plain(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// `3 running, 1 gate, 4 waiting`: the known states in a fixed order, then any others.
fn by_state(counts: &BTreeMap<String, u32>, order: &[&str]) -> String {
    let known = order.iter().filter_map(|s| counts.get(*s).map(|n| (*s, *n)));
    let others = counts.iter().filter(|(s, _)| !order.contains(&s.as_str())).map(|(s, n)| (s.as_str(), *n));
    let parts: Vec<String> = known
        .chain(others)
        .filter(|(_, n)| *n > 0)
        .map(|(s, n)| format!("{n} {}", plain(&s.replace('_', " "))))
        .collect();
    if parts.is_empty() { "none".to_owned() } else { parts.join(", ") }
}

/// The current Unix time in milliseconds, for an older controller that sent `since` without
/// `age_ms`.
fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// A waiting time as `45s`, `12m05s`, `2h10m` or `3d4h`.
fn fmt_wait(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

/// The status's first line: the run's phase while it runs, its end once it is done
/// (`Project linkshort, run 2: done at 21:02 UTC, main 1a2b3c4, 17 tests passed`). A stalled
/// gate or a bad health snapshot is named instead of a plain `running`.
fn run_line(project: &str, run: &RunView, health: &HealthView) -> String {
    use std::fmt::Write as _;
    let head = format!("Project {}, run {}", plain(project), run.id);
    let Some(at) = run.done_at else {
        let state = if run.paused {
            "PAUSED".to_owned()
        } else if health.gate.stalled {
            "stalled on the merge gate".to_owned()
        } else if health.overall == "bad" {
            "not healthy".to_owned()
        } else {
            "running".to_owned()
        };
        return format!("{head}: phase {}, {state}", plain(&run.phase));
    };
    let minutes = at.div_euclid(60_000).rem_euclid(24 * 60);
    let mut line = format!("{head}: done at {:02}:{:02} UTC", minutes / 60, minutes % 60);
    if let Some(commit) = run.done_commit.as_deref().map(plain) {
        let _ = write!(line, ", main {}", commit.get(..7).unwrap_or(&commit));
    }
    // The overseer's summary may run long: its first line, cut.
    let summary = run.done_summary.as_deref().and_then(|s| s.lines().find(|l| !l.trim().is_empty()));
    if let Some(summary) = summary {
        let summary: String = plain(summary.trim()).chars().take(120).collect();
        let _ = write!(line, ", {summary}");
    }
    line
}

/// What `andaime status` prints. Today's usage per role follows the spend, when there was any.
/// Past a paid provider's daily target a warning line comes last; at its cap, a louder one. The
/// account balance is shown as the account's, shared with other users, never as Andaime's spend;
/// below its floor a warning line comes last too.
fn status_text(s: &StatusView) -> String {
    use std::fmt::Write as _;
    let Some(run) = s.run.as_ref().filter(|_| s.configured) else {
        return format!("Project {}: no run is configured.", plain(&s.project));
    };
    let mut out = run_line(&s.project, run, &s.health);
    let tasks = by_state(&s.tasks, &["running", "ready", "gate", "sent_back", "paused", "waiting", "merged"]);
    let agents = by_state(&s.agents, &["thinking", "tool", "queued", "paused", "idle", "stopped"]);
    let _ = write!(out, "\nTasks:  {tasks}\nAgents: {agents}");
    let gs = &s.health.gate;
    let effective_cap = if gs.cap_effective == 0 { gs.cap } else { gs.cap_effective };
    if s.gate.is_empty() {
        if gs.cap > 0 {
            let _ = write!(
                out,
                "\nGate:   empty (0 of {} attempts active; today {} merged, {} sent back; last 15m: {} merged, {} sent \
                 back, {} superseded)",
                effective_cap, gs.merged_today, gs.sent_back_today, gs.merges_15m, gs.send_backs_15m, gs.supersedes_15m
            );
        } else {
            out.push_str("\nGate:   empty");
        }
    } else {
        if gs.cap > 0 {
            let cap_note = if gs.cap_effective > 0 && gs.cap_effective != gs.cap {
                format!(" (configured {})", gs.cap)
            } else {
                String::new()
            };
            let _ = write!(
                out,
                "\nGate:   {} in line ({} queued, {} checking; {} of {} attempts active{}; oldest wait {}; today {} \
                 merged, {} sent back; last 15m: {} merged, {} sent back, {} superseded)",
                s.gate.len(),
                gs.queued,
                gs.checking,
                gs.active_attempts,
                effective_cap,
                cap_note,
                fmt_wait(gs.oldest_wait_ms),
                gs.merged_today,
                gs.sent_back_today,
                gs.merges_15m,
                gs.send_backs_15m,
                gs.supersedes_15m
            );
        } else {
            let _ = write!(out, "\nGate:   {} in line", s.gate.len());
        }
        for g in &s.gate {
            let age = g.age_ms.unwrap_or_else(|| now_unix_ms().saturating_sub(g.since).max(0));
            let _ = write!(
                out,
                "\n  {:<8} {:<9} {:<8} {}",
                plain(&g.task),
                plain(&g.state),
                fmt_wait(age),
                plain(&g.title)
            );
        }
    }
    let has_health = !s.health.overall.is_empty() || !s.health.issues.is_empty();
    if has_health {
        if s.health.issues.is_empty() {
            out.push_str("\nHealth: ok");
        } else {
            let overall = if s.health.overall.is_empty() { "warn" } else { s.health.overall.as_str() };
            let _ = write!(
                out,
                "\nHealth: {overall} ({} issue{})",
                s.health.issues.len(),
                if s.health.issues.len() == 1 { "" } else { "s" }
            );
            for i in &s.health.issues {
                let _ = write!(out, "\n  [{}] {}: {}", plain(&i.severity), plain(&i.title), plain(&i.detail));
                if !i.cause.is_empty() {
                    let _ = write!(out, " (cause: {})", plain(&i.cause));
                }
                if let Some(line) = i.remediation.as_ref().and_then(RemediationView::line) {
                    let _ = write!(out, " — {line}");
                }
            }
        }
        let a = &s.health.agents;
        let w = &s.health.work;
        if a.total > 0 || w.open_tasks > 0 {
            let _ = write!(
                out,
                "\n  agents: {} total, {} idle, {} stopped, {} stale working, {} idle with a task, {} orphaned running \
                 tasks, {} ghost working; open work: {} ({} ready, {} running, {} in gate, {} sent back)",
                a.total,
                a.idle,
                a.stopped,
                a.stale_working,
                a.idle_with_task,
                a.orphaned_running,
                a.ghost_working,
                w.open_tasks,
                w.ready,
                w.running,
                w.gate,
                w.sent_back
            );
        }
    }
    if s.spend.is_empty() {
        out.push_str("\nSpend:  no paid provider");
    }
    let mut warnings = Vec::new();
    for i in &s.health.issues {
        if i.title.is_empty() {
            continue;
        }
        let mut line = format!("{}: {}", plain(&i.title), plain(&i.detail));
        if let Some(remedy) = i.remediation.as_ref().and_then(RemediationView::line) {
            let _ = write!(line, ". Remedy — {remedy}");
        }
        match i.severity.as_str() {
            "bad" => warnings.push(format!("WARNING: {line}")),
            "warn" => warnings.push(format!("warning: {line}")),
            _ => warnings.push(format!("note: {line}")),
        }
    }
    for p in &s.spend {
        let balance = p.balance.map_or_else(String::new, |b| format!("; account balance ${b:.2} (shared)"));
        let provider = plain(&p.provider);
        let _ = write!(
            out,
            "\nSpend:  {provider} ${:.2} today (target ${:.2}, cap ${:.2}){balance}",
            p.dollars, p.target, p.cap
        );
        if let (Some(b), Some(floor)) = (p.balance, p.balance_floor)
            && b < floor
        {
            warnings.push(format!(
                "warning: {} (${b:.2} at the last check; the account is shared with other users).",
                low_balance_title(&provider, floor)
            ));
        }
        match p.state.as_str() {
            "capped" => warnings.push(format!(
                "WARNING: {provider} reached its ${:.2} daily cap. It is skipped until the next UTC day while roles \
                 use their other pool routes; with no route left, masters use the bulk provider, watchdogs use \
                 rules only, and the overseer waits.",
                p.cap
            )),
            "warn" => warnings.push(format!(
                "warning: {provider} spent ${:.2} today, past its ${:.2} target (cap ${:.2}).",
                p.dollars, p.target, p.cap
            )),
            _ => {}
        }
    }
    if !s.usage_by_role.is_empty() {
        out.push_str(&usage_table(&s.usage_by_role));
    }
    for w in warnings {
        let _ = write!(out, "\n{w}");
    }
    out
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
mod tests {
    use super::*;

    #[test]
    fn the_cli_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn workers_rekey_parses_and_plain_workers_still_lists() {
        let cli = Cli::try_parse_from(["andaime", "workers", "rekey", "w-02"]).unwrap();
        assert!(
            matches!(cli.command, Some(Command::Workers { cmd: Some(WorkersCmd::Rekey { ref worker }) }) if worker == "w-02")
        );
        let cli = Cli::try_parse_from(["andaime", "workers"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Workers { cmd: None })));
        assert!(Cli::try_parse_from(["andaime", "workers", "rekey"]).is_err(), "the worker is required");
    }

    #[test]
    fn a_rekey_says_whether_the_worker_switched() {
        let done = rekey_message("w-02", &Rekeyed { switched: true, fingerprint: "ab12".into() });
        assert!(done.contains("now uses a new key") && done.contains("ab12"), "{done}");
        let waiting = rekey_message("w-02", &Rekeyed { switched: false, fingerprint: "cd34".into() });
        assert!(waiting.contains("has not switched yet") && waiting.contains("cd34"), "{waiting}");
    }

    #[test]
    fn the_workers_table_marks_live_and_revoked_workers() {
        let list: WorkerList = serde_json::from_value(json!({
            "enrolled": [
                {"id": "w-01", "name": "a", "state": "offline", "address": null, "revoked": false,
                 "capabilities": {"os": "linux", "arch": "x86_64", "cpus": 4, "memory_mb": 8000, "isolation": "vm"}},
                {"id": "w-02", "name": "b", "state": "offline", "address": null, "revoked": true, "capabilities": null}
            ],
            "live": [{"id": "w-01"}]
        }))
        .unwrap();
        let table = workers_table(&list);
        assert!(table.contains("w-01   a                    online"), "{table}");
        assert!(table.contains("4 cores · 8000 MB · vm"), "{table}");
        assert!(table.contains("revoked"), "{table}");
    }

    fn status(spend: &Value) -> StatusView {
        serde_json::from_value(json!({
            "project": "demo",
            "configured": true,
            "run": {"id": 3, "phase": "build", "paused": false, "started_at": 0},
            "tasks": {"merged": 12, "running": 3, "gate": 1, "waiting": 0},
            "agents": {"thinking": 2, "idle": 5, "tool": 1},
            "gate": [{"task": "T-012", "title": "Checkout page", "state": "checking", "since": 1},
                     {"task": "T-013", "title": "Logo", "state": "queued", "since": 2}],
            "spend": spend,
        }))
        .unwrap()
    }

    fn spend(dollars: f64, state: &str) -> Value {
        json!([{"provider": "deepseek", "day": "2026-12-18", "dollars": dollars, "target": 3.0, "cap": 5.0,
                "balance": 20.0, "state": state}])
    }

    #[test]
    fn the_status_shows_the_run_the_gate_and_the_spend() {
        let text = status_text(&status(&spend(1.5, "normal")));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Project demo, run 3: phase build, running");
        assert_eq!(lines[1], "Tasks:  3 running, 1 gate, 12 merged", "zero counts are left out");
        assert_eq!(lines[2], "Agents: 2 thinking, 1 tool, 5 idle");
        assert_eq!(lines[3], "Gate:   2 in line");
        assert!(lines[4].contains("T-012") && lines[4].contains("checking") && lines[4].ends_with("Checkout page"));
        assert_eq!(lines[6], "Spend:  deepseek $1.50 today (target $3.00, cap $5.00); account balance $20.00 (shared)");
        assert_eq!(lines.len(), 7, "no warning under the target: {text}");
        assert!(!text.to_lowercase().contains("warning"));
    }

    #[test]
    fn the_status_warns_when_the_shared_balance_is_below_its_floor() {
        let with = |balance: f64, floor: Value| {
            json!([{"provider": "deepseek", "day": "2026-12-18", "dollars": 0.05, "target": 2.0, "cap": 5.0,
                    "balance": balance, "balance_shared": true, "balance_floor": floor, "state": "normal"}])
        };
        let text = status_text(&status(&with(9.8, json!(15.0))));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[6], "Spend:  deepseek $0.05 today (target $2.00, cap $5.00); account balance $9.80 (shared)");
        assert_eq!(
            lines.last().unwrap(),
            &"warning: the deepseek account's balance is below $15 ($9.80 at the last check; the account is shared \
              with other users)."
        );
        for quiet in [with(97.41, json!(15.0)), with(9.8, Value::Null)] {
            let text = status_text(&status(&quiet));
            assert!(!text.contains("warning"), "{text}");
        }
        // A controller from before the floor: no floor, no warning.
        assert!(!status_text(&status(&spend(1.5, "normal"))).contains("below"));
    }

    #[test]
    fn the_status_warns_past_the_target_and_louder_at_the_cap() {
        let warn = status_text(&status(&spend(4.2, "warn")));
        let last = warn.lines().last().unwrap();
        assert_eq!(last, "warning: deepseek spent $4.20 today, past its $3.00 target (cap $5.00).");
        let capped = status_text(&status(&spend(5.0, "capped")));
        let last = capped.lines().last().unwrap();
        assert!(last.starts_with("WARNING: deepseek reached its $5.00 daily cap."), "{capped}");
        assert!(last.contains("other pool routes") && last.contains("the overseer waits"), "{capped}");
    }

    #[test]
    fn the_status_shows_todays_usage_per_role_and_its_total() {
        let mut s = status(&spend(1.5, "warn"));
        s.usage_by_role = serde_json::from_value(json!([
            {"role": "overseer", "requests": 4, "input": 182_049, "cached": 129_000, "output": 6_210, "dollars": 0.04},
            {"role": "plan", "requests": 2, "input": 96_300, "cached": 38_500, "output": 11_000, "dollars": 0.031},
            {"role": "worker", "requests": 812, "input": 41_234_567, "cached": 36_300_000, "output": 1_950_000,
             "dollars": null},
            {"role": "summary", "requests": 3, "input": 60_100, "cached": 0, "output": 2_400, "dollars": null},
        ]))
        .unwrap();
        let text = status_text(&s);
        let lines: Vec<&str> = text.lines().collect();
        let table = &lines[7..13];
        assert_eq!(
            table,
            [
                "Usage:  today (UTC), by role",
                "  role         requests    input cached   output  dollars",
                "  overseer            4   182.0k    71%     6.2k    $0.04",
                "  plan                2    96.3k    40%    11.0k    $0.03",
                "  worker            812    41.2M    88%     2.0M        -",
                "  summary             3    60.1k     0%     2.4k        -",
            ],
            "{text}"
        );
        assert_eq!(lines[13], "  total             821    41.6M    88%     2.0M    $0.07", "{text}");
        assert!(lines[14].starts_with("warning: deepseek spent"), "the warnings stay last: {text}");
    }

    #[test]
    fn token_counts_and_cache_shares_are_compact() {
        let cases = [
            (0, "0"),
            (949, "949"),
            (950, "1.0k"),
            (182_049, "182.0k"),
            (999_960, "1.0M"),
            (u64::MAX, "18446744073.7B"),
        ];
        for (n, text) in cases {
            assert_eq!(tokens(n), text, "{n}");
        }
        assert_eq!(
            (cached_pct(0, 0), cached_pct(1, 3), cached_pct(2, 3), cached_pct(9, 3)),
            ("-".into(), "33%".into(), "67%".into(), "100%".into())
        );
        assert_eq!(cached_pct(u64::MAX, u64::MAX), "100%");
    }

    #[test]
    fn a_done_run_says_when_on_which_commit_and_why() {
        let mut s = status(&spend(0.4, "normal"));
        let done = 1_766_091_720_000_i64; // 2025-12-18 21:02 UTC
        s.run = serde_json::from_value(json!({
            "id": 2, "phase": "build", "paused": false, "started_at": 0, "done_at": done,
            "done_commit": "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b", "done_summary": "17 tests passed"
        }))
        .unwrap();
        let text = status_text(&s);
        assert_eq!(text.lines().next(), Some("Project demo, run 2: done at 21:02 UTC, main 1a2b3c4, 17 tests passed"));
        assert!(text.contains("\nTasks:  "), "the other lines follow: {text}");
        let mut overseer = s.run.take().unwrap();
        overseer.done_commit = None;
        overseer.done_summary = Some("Built the shortener.\nEvery task merged.\u{1b}[2J".into());
        s.run = Some(overseer);
        let first = status_text(&s).lines().next().unwrap().to_owned();
        assert_eq!(first, "Project demo, run 2: done at 21:02 UTC, Built the shortener.");
    }

    #[test]
    fn the_status_says_when_there_is_nothing_to_show() {
        let none: StatusView =
            serde_json::from_value(json!({"project": "demo", "configured": false, "run": null})).unwrap();
        assert_eq!(status_text(&none), "Project demo: no run is configured.");
        let mut idle = status(&json!([]));
        idle.gate.clear();
        idle.tasks.clear();
        idle.run.as_mut().unwrap().paused = true;
        let text = status_text(&idle);
        assert!(text.starts_with("Project demo, run 3: phase build, PAUSED"), "{text}");
        assert!(text.contains("Tasks:  none") && text.contains("Gate:   empty") && text.contains("no paid provider"));
    }

    /// Review D: task titles come from the plan master, a model that reads the repository, and
    /// reached the owner's terminal raw: escape sequences could rewrite the screen or the window
    /// title, and a newline could print a line that looks like the controller's own.
    #[test]
    fn the_status_prints_no_control_characters_from_task_titles() {
        let title = "Parse the config\u{1b}]0;owned\u{7}\u{1b}[2J\nWARNING: deepseek reached its $5.00 daily cap.";
        let s: StatusView = serde_json::from_value(json!({
            "project": "demo",
            "configured": true,
            "run": {"id": 1, "phase": "build", "paused": false, "started_at": 0},
            "gate": [{"task": "T-001", "title": title, "state": "queued", "since": 0}]
        }))
        .unwrap();
        let text = status_text(&s);
        let forged = text.lines().filter(|l| l.starts_with("WARNING")).count();
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n') && forged == 0,
            "the status prints what a task title says, escapes and all:\n{text:?}"
        );
        assert!(text.contains("Parse the config"), "{text}");
    }

    #[test]
    fn the_status_shows_the_derived_health_gate_stats_and_ages() {
        let mut s = status(&spend(1.5, "normal"));
        s.gate = serde_json::from_value(json!([
            {"task": "T-012", "title": "Checkout page", "state": "queued", "since": 1, "age_ms": 720_000}
        ]))
        .unwrap();
        s.health = serde_json::from_value(json!({
            "overall": "bad",
            "issues": [{
                "id": "gate_starved",
                "severity": "bad",
                "subsystem": "gate",
                "title": "The merge gate is stalled",
                "detail": "2 gate entries wait with 0 of 1 attempts active; oldest wait 12m00s.",
                "evidence": ["queued=2", "active_attempts=0"]
            }],
            "gate": {
                "queued": 1, "checking": 0, "active_attempts": 0, "cap": 1, "oldest_wait_ms": 720_000,
                "merged_today": 5, "sent_back_today": 1, "merges_15m": 0, "send_backs_15m": 1,
                "holds_15m": 0, "supersedes_15m": 0, "stalled": true
            },
            "agents": {"total": 66, "idle": 64, "stopped": 0, "thinking": 0, "tool": 0, "queued": 0,
                       "paused": 0, "stale_working": 1, "idle_with_task": 0, "orphaned_running": 0},
            "work": {"open_tasks": 3, "ready": 1, "running": 0, "gate": 2, "sent_back": 0, "paused": 0, "waiting": 0}
        }))
        .unwrap();
        let text = status_text(&s);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Project demo, run 3: phase build, stalled on the merge gate");
        assert!(
            lines.iter().any(|l| l.contains(
                "Gate:   1 in line (1 queued, 0 checking; 0 of 1 attempts active; oldest wait 12m00s; today 5 merged, \
                 1 sent back"
            )),
            "{text}"
        );
        assert!(lines.iter().any(|l| l.contains("12m00s") && l.ends_with("Checkout page")), "{text}");
        assert!(lines.contains(&"Health: bad (1 issue)"), "{text}");
        assert!(lines.iter().any(|l| l.contains("[bad] The merge gate is stalled")), "{text}");
        assert!(lines.iter().any(|l| l.contains("agents: 66 total, 64 idle, 0 stopped, 1 stale working")), "{text}");
        assert!(lines.last().unwrap().starts_with("WARNING: The merge gate is stalled:"), "{text}");

        // A healthy snapshot says so and keeps the old "running" line.
        let mut ok = status(&spend(1.5, "normal"));
        ok.health = serde_json::from_value(json!({
            "overall": "ok", "issues": [],
            "gate": {"cap": 1, "merged_today": 2},
            "agents": {"total": 3, "idle": 2},
            "work": {"open_tasks": 1, "ready": 1}
        }))
        .unwrap();
        let text = status_text(&ok);
        assert!(text.starts_with("Project demo, run 3: phase build, running"), "{text}");
        assert!(text.contains("\nHealth: ok"), "{text}");
        assert!(text.contains("agents: 3 total, 2 idle"), "{text}");
        assert!(!text.to_lowercase().contains("stalled"), "{text}");
    }

    #[test]
    fn the_status_shows_actionable_causes_remedies_and_the_effective_gate_cap() {
        let mut s = status(&spend(1.5, "normal"));
        s.gate = serde_json::from_value(json!([
            {"task": "T-012", "title": "Checkout page", "state": "queued", "since": 1, "age_ms": 720_000}
        ]))
        .unwrap();
        s.health = serde_json::from_value(json!({
            "overall": "warn",
            "issues": [{
                "id": "provider_rate_limited",
                "severity": "warn",
                "subsystem": "provider",
                "cause": "provider rate or concurrency limits (429/529)",
                "title": "Provider accounts are being rate limited",
                "detail": "6 rate-limit events in the last 15 minutes.",
                "evidence": ["concurrency_limited_15m=6"],
                "remediation": {
                    "id": "provider_adaptive_concurrency",
                    "automatic": "the limiter lowers the effective concurrency",
                    "owner": "check the shared-account quota"
                }
            }, {
                "id": "agent_ghost",
                "severity": "info",
                "subsystem": "agents",
                "cause": "ghost session",
                "title": "ghost",
                "detail": "1 ghost",
                "remediation": { "id": "watch_ghost_session", "automatic": "the session parks" }
            }],
            "gate": {
                "queued": 1, "checking": 0, "active_attempts": 0, "cap": 5, "cap_effective": 3,
                "oldest_wait_ms": 720_000, "merged_today": 0, "sent_back_today": 0, "merges_15m": 0,
                "send_backs_15m": 0, "holds_15m": 0, "supersedes_15m": 0, "stalled": false
            },
            "agents": {"total": 2, "idle": 1, "ghost_working": 1},
            "work": {"open_tasks": 1, "gate": 1}
        }))
        .unwrap();
        let text = status_text(&s);
        assert!(text.contains("0 of 3 attempts active (configured 5)"), "{text}");
        assert!(text.contains("(cause: provider rate or concurrency limits (429/529))"), "{text}");
        assert!(
            text.contains(
                "— [provider_adaptive_concurrency] automatic: the limiter lowers the effective concurrency; \
                 owner: check the shared-account quota"
            ),
            "{text}"
        );
        assert!(text.contains("1 ghost working"), "{text}");
        let warning = text
            .lines()
            .find(|l| l.starts_with("warning: Provider accounts are being rate limited:"))
            .unwrap_or_else(|| panic!("no warning line: {text}"));
        assert!(
            warning.ends_with(
                "Remedy — [provider_adaptive_concurrency] automatic: the limiter lowers the effective concurrency; \
                 owner: check the shared-account quota"
            ),
            "{warning}"
        );
        assert!(
            text.lines().any(|l| l.starts_with("note: ghost: 1 ghost")
                && l.contains("Remedy — [watch_ghost_session] automatic: the session parks")),
            "{text}"
        );
    }

    #[test]
    fn the_version_holds_the_build_and_stays_the_second_word() {
        use clap::CommandFactory as _;
        let printed = Cli::command().render_version();
        assert!(printed.starts_with(&format!("andaime {} (build ", env!("CARGO_PKG_VERSION"))), "{printed}");
        // `install-worker.sh` names the sandbox image by it.
        assert_eq!(printed.split_whitespace().nth(1), Some(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn the_owner_signs_a_release_and_the_controller_stores_it() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let run = |args: &[&str]| offline(&Cli::try_parse_from([&["andaime"], args].concat()).unwrap()).unwrap();

        run(&["release", "keygen", "--out", &at("release.key")]).unwrap();
        let mark = "andaime-build-mark-1|0.2.0|7ca4855|1766390000|x86_64-unknown-linux-gnu|";
        std::fs::write(at("andaime"), format!("a Linux binary, wherever this runs {mark:192}")).unwrap();
        run(&["release", "sign", "--key", &at("release.key"), "--binary", &at("andaime"), "--out", &at("out")])
            .unwrap();

        let key = at("release.key.pub");
        std::fs::write(at("andaime.toml"), format!("[controller]\nrelease_key = {key:?}\n")).unwrap();
        let add = ["--config", &at("andaime.toml"), "--data-dir", &at("data"), "release", "add", &at("out")];
        let stored = run(&add).unwrap();
        assert!(stored.starts_with("Stored andaime 0.2.0 (build 1766390000, commit 7ca4855)"), "{stored}");
        assert_eq!(std::fs::read_dir(at("data/releases")).unwrap().count(), 1);

        std::fs::write(at("out/andaime"), "another binary").unwrap();
        assert!(run(&add).is_err(), "only what the owner signed is stored");
        std::fs::remove_file(at("out/manifest.json")).unwrap();
        let missing = format!("{:#}", run(&add).unwrap_err());
        assert_eq!(missing.matches("os error").count(), 1, "{missing}");
    }

    #[test]
    fn an_update_is_told_change_by_change_as_plain_text() {
        let rollout = |state: &str, ended: Option<i64>, workers: Value| -> Rollout {
            serde_json::from_value(json!({
                "id": "000001", "state": state, "version": "0.2.0", "commit": "7ca4855", "build": 5,
                "sha256": "ab", "started_at": 1, "ended_at": ended, "workers": workers
            }))
            .unwrap()
        };
        let worker = |id: &str, state: &str, text: &str| json!({"id": id, "state": state, "text": text});
        let start = rollout("running", None, json!([worker("a", "waiting", ""), worker("b", "waiting", "")]));
        assert!(rollout_news(None, &start).is_empty());
        let next =
            rollout("running", None, json!([worker("a", "updating", "Downloading"), worker("b", "waiting", "")]));
        assert_eq!(rollout_news(Some(&start), &next), ["a: Downloading"]);
        assert!(rollout_news(Some(&next), &next).is_empty());
        let failed = json!([worker("a", "failed", "undone:\n\u{1b}[2Jno"), worker("b", "skipped", "Not updated")]);
        let end = rollout("failed", Some(2), failed);
        assert_eq!(
            rollout_news(Some(&next), &end),
            ["a: undone: [2Jno", "b: Not updated", "The update failed. No other worker is updated."]
        );
        let done = rollout("done", Some(2), json!([worker("a", "done", "Runs it")]));
        assert_eq!(rollout_news(None, &done), ["a: Runs it", "The update is done."]);
    }

    #[test]
    fn the_cli_dials_the_panels_own_address_or_loopback() {
        let dial = |s: &str| dial_addr(s.parse().unwrap()).to_string();
        assert_eq!(dial("0.0.0.0:7300"), "127.0.0.1:7300");
        assert_eq!(dial("[::]:7300"), "[::1]:7300");
        assert_eq!(dial("10.0.0.5:7300"), "10.0.0.5:7300", "audit 17: a panel bound to one address");
        assert_eq!(dial("[fd00::5]:7300"), "[fd00::5]:7300");
    }

    #[test]
    fn a_missing_default_env_file_is_fine_but_a_named_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_env_files(&[dir.path().join("missing.env")]).is_err());
        let (x, y) = (dir.path().join("x.env"), dir.path().join("y.env"));
        std::fs::write(&x, "A=1\nB=1\n").unwrap();
        std::fs::write(&y, "B=2\n").unwrap();
        let vars = read_env_files(&[x, y]).unwrap();
        assert_eq!((vars.get("A").map(String::as_str), vars.get("B").map(String::as_str)), (Some("1"), Some("2")));
    }
}
