//! The words of the command line.

use crate::{bench, fake};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

pub(super) const DEFAULT_CONFIG: &str = "/etc/andaime/andaime.toml";

#[derive(Parser)]
#[command(name = "andaime", version = andaime_release::version_line(), about = "A long-running multi-agent coding machine.")]
pub(super) struct Cli {
    /// Run the controller or a worker. Without a command, `--mode` is required.
    #[arg(long, value_enum, global = true)]
    pub(super) mode: Option<Mode>,
    /// The controller's settings (andaime.toml). Admin commands read it to find the data dir
    /// and the panel port.
    #[arg(long, env = "ANDAIME_CONFIG", global = true)]
    pub(super) config: Option<PathBuf>,
    /// State directory: overrides the config's `controller.data_dir`; for a worker, its
    /// identity and journal.
    #[arg(long, env = "ANDAIME_DATA_DIR", global = true)]
    pub(super) data_dir: Option<PathBuf>,
    /// `NAME=value` lines the config's `*_env` settings may name (API keys). May be given more
    /// than once; a later file wins. Default: `./.env` if it exists. Read by the controller only.
    #[arg(long, env = "ANDAIME_ENV_FILE", global = true)]
    pub(super) env_file: Vec<PathBuf>,
    #[command(flatten)]
    pub(super) worker: WorkerArgs,
    #[command(subcommand)]
    pub(super) command: Option<Command>,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Mode {
    Controller,
    Worker,
}

#[derive(Args)]
pub(super) struct WorkerArgs {
    /// Worker mode: the controller's worker port, `host[:port]` (default port 7301).
    #[arg(long, env = "ANDAIME_CONTROLLER")]
    pub(super) controller: Option<String>,
    /// Worker mode: an enrollment token, needed only for the first start.
    #[arg(long, env = "ANDAIME_TOKEN", hide_env_values = true)]
    pub(super) token: Option<String>,
    /// Worker mode: where tool calls run.
    #[arg(long, env = "ANDAIME_WORKSPACE")]
    pub(super) workspace: Option<PathBuf>,
    /// Worker mode: a name for the panel (default: the host name).
    #[arg(long)]
    pub(super) name: Option<String>,
    /// Worker mode: labels the scheduler can match (repeatable).
    #[arg(long = "label")]
    pub(super) labels: Vec<String>,
    /// Worker mode: how many tool calls run at once (default: the number of cores).
    #[arg(long)]
    pub(super) slots: Option<u32>,
    /// Worker mode: the port of the relay for services with a hidden key. It listens only for this
    /// machine and the containers on it, and only once a project has such a service.
    #[arg(long, env = "ANDAIME_SERVICES_PORT", default_value_t = andaime_worker::services::DEFAULT_PORT)]
    pub(super) services_port: u16,
}

#[derive(Subcommand)]
pub(super) enum Command {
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
pub(super) enum ReleaseCmd {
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
pub(super) enum WorkersCmd {
    /// Give a worker a new key and certificate now, as when its key may have been exposed. The
    /// worker must be connected; once it uses the new certificate, the old one is refused.
    Rekey { worker: String },
}

#[derive(Subcommand)]
pub(super) enum RepoCmd {
    /// Put a git checkout's current commit on the project's empty main. The checkout must be on
    /// the controller's machine and readable by the controller.
    Import {
        /// The checkout's folder.
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
pub(super) enum TokenCmd {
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

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
