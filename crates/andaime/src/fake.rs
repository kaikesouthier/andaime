//! `andaime fake-provider`: the scriptable fake model provider (`andaime-fake`) on a port, for
//! chaos and end-to-end runs. One log line per request.

use andaime_fake::{FakeOptions, FakeServer, Script};
use anyhow::{Context, Result};
use clap::Args;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Args)]
pub(crate) struct FakeArgs {
    /// Where to listen.
    #[arg(long, default_value = "127.0.0.1:8099")]
    listen: SocketAddr,
    /// The script, in TOML (see examples/fake/linkshort.toml).
    #[arg(long)]
    script: PathBuf,
    /// The environment variable that holds the key clients must send as a bearer token.
    #[arg(long, default_value = "FAKE_KEY")]
    key_env: String,
    /// Requests answered at once; past it, 429.
    #[arg(long, default_value_t = 256)]
    max_streams: u32,
    /// The largest request body, in bytes.
    #[arg(long, default_value_t = 8 << 20)]
    max_request_bytes: usize,
}

pub(crate) async fn run(args: &FakeArgs) -> Result<ExitCode> {
    let path = &args.script;
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let script = Script::from_toml(&text).with_context(|| format!("in {}", path.display()))?;
    let key = std::env::var(&args.key_env)
        .ok()
        .filter(|k| !k.trim().is_empty())
        .with_context(|| format!("set {} to the key clients must send", args.key_env))?;
    if !args.listen.ip().is_loopback() {
        tracing::warn!(listen = %args.listen, "the fake provider listens beyond loopback, over plain HTTP");
    }
    let options = FakeOptions {
        listen: args.listen,
        key,
        max_request_bytes: args.max_request_bytes,
        max_streams: args.max_streams,
    };
    let (addr, fake) = FakeServer::start_with(script, options).await?;
    crate::report(&format!(
        "Serving {} on http://{addr}/v1 with the key in {}. Stats: GET /fake/stats. Ctrl-C stops it.",
        path.display(),
        args.key_env
    ));
    crate::wait_for_signal().await;
    let stats = fake.stats();
    fake.shutdown().await;
    let outcomes: Vec<String> = stats.outcomes.iter().map(|(o, n)| format!("{o} {n}")).collect();
    crate::report(&format!("Served {} requests: {}.", stats.requests, outcomes.join(", ")));
    Ok(ExitCode::SUCCESS)
}
