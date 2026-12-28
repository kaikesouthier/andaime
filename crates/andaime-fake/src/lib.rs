//! A scriptable fake of an OpenAI-compatible model provider, for tests, chaos runs and
//! end-to-end runs: it answers `POST /v1/chat/completions` (streamed or not) the way a
//! [`Script`] says, and misbehaves the way real providers do, on purpose and repeatably.
//!
//! - **Rules** match a request (model, system prompt, first and last user message, last tool
//!   result, tools offered, `tool_choice`, turn) and answer with text and tool calls whose values can
//!   come from the request (`{{task}}` from a regex group).
//! - **Faults** fire by seeded probability or on a fixed sequence: 429s (account or model),
//!   5xx and proxy error pages, empty, lazy, dropped, cut or filtered answers, invented absolute
//!   paths, broken tool-call JSON, a slow first token, a token rate. A start-rate limit
//!   imitates a provider account's.
//! - `GET /fake/stats` counts requests by outcome; `POST /fake/script` replaces the script.
//!
//! ```no_run
//! use andaime_fake::{FakeServer, Reply, Rule, Script, TEST_KEY};
//! use serde_json::json;
//!
//! # async fn run() -> Result<(), andaime_fake::FakeError> {
//! let script = Script {
//!     rules: vec![Rule::new("writer").reply(Reply::call("write", json!({"path": "app.py", "content": "x = 1\n"})))],
//!     ..Script::default()
//! };
//! let (addr, fake) = FakeServer::start(script).await?;
//! // Point a client at fake.base_url() (http://127.0.0.1:<port>/v1) with the key TEST_KEY.
//! # let _ = (addr, TEST_KEY);
//! println!("{} answered {} requests", fake.base_url(), fake.stats().requests);
//! # Ok(())
//! # }
//! ```

mod answer;
mod engine;
mod request;
mod script;
mod server;
mod stats;
mod template;

pub use script::{Call, Cursor, Fault, FaultKind, Reply, Role, Rule, Script, ScriptError, StartLimit, StreamShape};
pub use stats::{Outcome, Served, Stats};

use axum::serve::ListenerExt as _;
use engine::{Compiled, Engine};
use server::Shared;
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The key [`FakeOptions::default`] requires. Only for tests: it is public.
pub const TEST_KEY: &str = "sk-fake-0123456789abcdef";

/// How long [`FakeHandle::shutdown`] waits for open connections to close.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// How to run the server.
#[derive(Clone)]
pub struct FakeOptions {
    /// Default `127.0.0.1:0`: a free port on loopback.
    pub listen: SocketAddr,
    /// The bearer key every request must carry. Default [`TEST_KEY`].
    pub key: String,
    /// Largest request body. Default 8 MiB.
    pub max_request_bytes: usize,
    /// Requests answered at once; past it, 429 `concurrency_limit_exceeded`. Default 256.
    pub max_streams: u32,
}

impl Default for FakeOptions {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            key: TEST_KEY.to_owned(),
            max_request_bytes: 8 << 20,
            max_streams: 256,
        }
    }
}

impl fmt::Debug for FakeOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeOptions")
            .field("listen", &self.listen)
            .field("key", &"<redacted>")
            .field("max_request_bytes", &self.max_request_bytes)
            .field("max_streams", &self.max_streams)
            .finish()
    }
}

/// Why the server did not start.
#[derive(Debug, thiserror::Error)]
pub enum FakeError {
    #[error(transparent)]
    Script(#[from] ScriptError),
    #[error("cannot listen on {addr}: {source}")]
    Listen { addr: SocketAddr, source: std::io::Error },
    #[error("invalid options: {0}")]
    Options(&'static str),
}

/// Starts fake providers.
#[derive(Debug)]
pub struct FakeServer;

impl FakeServer {
    /// Serves `script` on a free loopback port, with [`TEST_KEY`].
    ///
    /// # Errors
    /// The script is invalid, or the port cannot be bound.
    pub async fn start(script: Script) -> Result<(SocketAddr, FakeHandle), FakeError> {
        Self::start_with(script, FakeOptions::default()).await
    }

    /// Serves `script` as `options` say. The server runs until the handle is shut down or
    /// dropped.
    ///
    /// # Errors
    /// The script or the options are invalid, or the address cannot be bound.
    pub async fn start_with(script: Script, options: FakeOptions) -> Result<(SocketAddr, FakeHandle), FakeError> {
        if options.key.trim().is_empty() {
            return Err(FakeError::Options("key: must not be empty"));
        }
        if options.max_streams == 0 {
            return Err(FakeError::Options("max_streams: must be at least 1"));
        }
        if options.max_request_bytes == 0 {
            return Err(FakeError::Options("max_request_bytes: must be at least 1"));
        }
        let compiled = Compiled::new(&script)?;
        let listener = tokio::net::TcpListener::bind(options.listen)
            .await
            .map_err(|source| FakeError::Listen { addr: options.listen, source })?;
        let addr = listener.local_addr().map_err(|source| FakeError::Listen { addr: options.listen, source })?;
        let shared = Arc::new(Shared {
            key: options.key.trim().to_owned(),
            max_request_bytes: options.max_request_bytes,
            max_streams: options.max_streams,
            engine: Mutex::new(Engine::new(compiled, tokio::time::Instant::now())),
            recorder: Mutex::default(),
            in_flight: AtomicU32::new(0),
            shutdown: CancellationToken::new(),
        });
        // Small chunks must leave at once, not wait for the previous one's ACK.
        let listener = listener.tap_io(|tcp| {
            if let Err(e) = tcp.set_nodelay(true) {
                tracing::debug!(error = %e, "cannot set TCP_NODELAY");
            }
        });
        let app = server::router(Arc::clone(&shared));
        let stop = shared.shutdown.clone();
        let task = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).with_graceful_shutdown(stop.cancelled_owned()).await {
                tracing::warn!(error = %e, "the fake provider stopped serving");
            }
        });
        tracing::info!(target: "andaime_fake", %addr, "fake provider listening");
        Ok((addr, FakeHandle { addr, shared, task: Some(task) }))
    }
}

/// A running fake. Dropping it stops the server.
pub struct FakeHandle {
    addr: SocketAddr,
    shared: Arc<Shared>,
    task: Option<JoinHandle<()>>,
}

impl fmt::Debug for FakeHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeHandle").field("addr", &self.addr).finish_non_exhaustive()
    }
}

impl FakeHandle {
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The API root a client is configured with: `http://<addr>/v1`.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    /// The key requests must carry.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.shared.key
    }

    /// What has been served so far.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.shared.stats()
    }

    /// Replaces the script; its cursors, counters and start limit begin afresh. The stats
    /// carry on.
    ///
    /// # Errors
    /// The script is invalid; the old one stays.
    pub fn set_script(&self, script: &Script) -> Result<(), ScriptError> {
        self.shared.replace(script).map(drop)
    }

    /// Stops accepting requests, cuts the streams still open, and waits (a few seconds at
    /// most) for the connections to close.
    pub async fn shutdown(mut self) {
        self.shared.shutdown.cancel();
        if let Some(task) = self.task.take()
            && tokio::time::timeout(SHUTDOWN_GRACE, task).await.is_err()
        {
            tracing::warn!("the fake provider's connections did not close in time");
        }
    }
}

impl Drop for FakeHandle {
    fn drop(&mut self) {
        self.shared.shutdown.cancel();
    }
}
