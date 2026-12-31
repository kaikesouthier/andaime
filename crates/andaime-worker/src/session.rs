//! One session with the controller, from its welcome to its end.

use crate::calls::{drained, handle};
use crate::channel::{Ws, dial, recv, recv_answer, send};
use crate::config::WorkerConfig;
use crate::renew::{Identities, Renewer};
use crate::{Shared, VERSION, WorkerError, caps, renew};
use andaime_proto::{ControllerMsg, PROTOCOL_VERSION, SandboxCaps, WorkerMsg};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

/// How a session ended without an error.
pub(crate) enum Ended {
    /// The controller closed the channel, or the worker is stopping.
    Closed,
    /// A renewed certificate was saved: the next session uses it, and closes this socket once it
    /// is welcomed.
    Renewed(Box<Ws>),
}

/// One session: the open channel, and what each side has been told on it.
struct Session<'a> {
    cfg: &'a WorkerConfig,
    ids: &'a mut Identities,
    shared: &'a Arc<Shared>,
    ws: Ws,
    /// What the controller knows of the sandboxes; it hears of every change.
    told: SandboxCaps,
    renewer: Renewer,
}

pub(crate) async fn session(
    cfg: &WorkerConfig,
    ids: &mut Identities,
    handover: Option<Box<Ws>>,
    shared: &Arc<Shared>,
    outbound: &mut mpsc::Receiver<WorkerMsg>,
    shutdown: &CancellationToken,
) -> Result<Ended, WorkerError> {
    let tls = ids.active().client_config()?;
    let mut ws = dial(&cfg.controller, Arc::clone(&tls)).await?;
    // Before the probe: a change after it is then heard of in `serve`.
    let sandboxes = shared.sandboxes.subscribe();
    let sandbox = shared.executor.sandboxes().probe().await;
    if let Some(problem) = &sandbox.problem {
        tracing::info!(%problem, "agent sandboxes are not available on this worker");
    }
    let heartbeat = greet(&mut ws, cfg, &ids.active().worker_id, shared, sandbox.clone()).await?;
    // Welcomed with a renewed certificate: the controller now refuses the old one, so it goes.
    if ids.accepted(&cfg.data_dir)? {
        tracing::info!("now using the renewed certificate; the old key is gone");
    }
    shared.relay.welcomed(Arc::clone(&tls));
    shared.updates.welcomed(tls).await;
    if let Some(mut old) = handover
        && let Err(e) = (*old).close(None).await
    {
        tracing::debug!(error = %e, "closing the session before the renewal");
    }
    let mut session = Session { cfg, ids, shared, ws, told: sandbox, renewer: Renewer::default() };
    if session.ids.current.renewal_due() {
        session.renew_before_end().await?;
    }
    session.serve(heartbeat, sandboxes, outbound, shutdown).await
}

/// Says who this worker is and what it can do, and waits for the welcome: how often the controller
/// wants to hear of it.
async fn greet(
    ws: &mut Ws,
    cfg: &WorkerConfig,
    id: &str,
    shared: &Shared,
    sandbox: SandboxCaps,
) -> Result<Duration, WorkerError> {
    let hello = WorkerMsg::Hello {
        protocol: PROTOCOL_VERSION,
        version: VERSION.into(),
        name: cfg.name.clone(),
        capabilities: shared.capabilities(cfg, sandbox),
        running: shared.executor.running_ids(),
    };
    send(ws, &hello).await?;
    match recv_answer(ws, "waiting for the welcome").await? {
        ControllerMsg::Welcome { worker_id, heartbeat_secs } => {
            if worker_id != id {
                tracing::warn!(got = %worker_id, "the controller knows this worker under another id");
            }
            tracing::info!(controller = %cfg.controller, "connected");
            Ok(Duration::from_secs(u64::from(heartbeat_secs.clamp(1, 300))))
        }
        ControllerMsg::Refused { reason } => Err(WorkerError::Refused(reason)),
        _ => Err(WorkerError::Unexpected("not a welcome")),
    }
}

/// Ticks every `period`, for the first time once it has passed.
fn every(period: Duration) -> Interval {
    let mut tick = tokio::time::interval_at(Instant::now() + period, period);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick
}

impl Session<'_> {
    /// Passes messages both ways until the session ends.
    async fn serve(
        mut self,
        heartbeat: Duration,
        mut sandboxes: watch::Receiver<SandboxCaps>,
        outbound: &mut mpsc::Receiver<WorkerMsg>,
        shutdown: &CancellationToken,
    ) -> Result<Ended, WorkerError> {
        let mut check = every(renew::CHECK_EVERY);
        let mut tick = every(heartbeat);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    if let Err(e) = self.ws.close(None).await {
                        tracing::debug!(error = %e, "closing the control channel");
                    }
                    return Ok(Ended::Closed);
                }
                _ = check.tick() => {
                    if self.ids.current.renewal_due() && !self.renewer.waiting() {
                        self.renew_before_end().await?;
                    }
                }
                _ = tick.tick() => self.send_heartbeat().await?,
                Ok(()) = sandboxes.changed() => {
                    let now = sandboxes.borrow_and_update().clone();
                    self.tell_sandboxes(now).await?;
                }
                Some(msg) = outbound.recv() => self.pass_on(&msg).await?,
                incoming = recv(&mut self.ws) => {
                    let Some(msg) = incoming? else { return Ok(Ended::Closed) };
                    if self.hear(msg).await? {
                        return Ok(Ended::Renewed(Box::new(self.ws)));
                    }
                }
            }
        }
    }

    async fn renew_before_end(&mut self) -> Result<(), WorkerError> {
        tracing::info!("the certificate ends soon: asking for a new one");
        self.ask_renewal().await
    }

    /// Sends a renewal request with a new key. A key that cannot be made is logged, not fatal: the
    /// session goes on, and the next check tries again.
    async fn ask_renewal(&mut self) -> Result<(), WorkerError> {
        match self.renewer.request(&self.cfg.name) {
            Ok(request) => send(&mut self.ws, &request).await,
            Err(e) => {
                tracing::warn!(error = %e, "could not make a key to renew the certificate");
                Ok(())
            }
        }
    }

    async fn send_heartbeat(&mut self) -> Result<(), WorkerError> {
        let egress = self.shared.executor.sandboxes().egress().totals();
        let load = caps::load_at(self.shared.executor.running_count(), egress, &self.cfg.workspace, &self.cfg.data_dir);
        send(&mut self.ws, &WorkerMsg::Heartbeat { load }).await
    }

    /// Tells the controller what the sandboxes can do `now`, if that is new to it.
    async fn tell_sandboxes(&mut self, now: SandboxCaps) -> Result<(), WorkerError> {
        if now == self.told {
            return Ok(());
        }
        tracing::info!(ready = now.ready, problem = now.problem.as_deref(), "what the sandboxes can do changed");
        self.told.clone_from(&now);
        let capabilities = self.shared.capabilities(self.cfg, now);
        send(&mut self.ws, &WorkerMsg::Capabilities { capabilities }).await
    }

    /// Sends what a call has to say. After the last result of a worker that takes no more calls,
    /// the controller hears that it is drained.
    async fn pass_on(&mut self, msg: &WorkerMsg) -> Result<(), WorkerError> {
        send(&mut self.ws, msg).await?;
        if matches!(msg, WorkerMsg::ExecDone { .. })
            && self.shared.draining.load(Ordering::Relaxed)
            && self.shared.executor.running_count() == 0
        {
            send(&mut self.ws, &drained(self.shared)).await?;
        }
        Ok(())
    }

    /// Does what the controller says. Whether the session ends with it: a renewed certificate is
    /// saved, and the next session uses it.
    async fn hear(&mut self, msg: ControllerMsg) -> Result<bool, WorkerError> {
        match msg {
            ControllerMsg::Rekey => {
                tracing::info!("the controller asked for a new key");
                self.ask_renewal().await?;
            }
            ControllerMsg::Renewed { cert_pem } => match self.renewer.renewed(&self.ids.current, &cert_pem) {
                Ok(next) => {
                    self.ids.stage(next, &self.cfg.data_dir)?;
                    tracing::info!("got a renewed certificate; reconnecting with it");
                    return Ok(true);
                }
                Err(e) => tracing::warn!(error = %e, "ignored a renewed certificate"),
            },
            ControllerMsg::RenewRefused { reason } => {
                tracing::warn!(%reason, "the controller did not renew the certificate; the next check asks again");
            }
            other => {
                if let Some(reply) = handle(self.shared, other)? {
                    send(&mut self.ws, &reply).await?;
                }
            }
        }
        Ok(false)
    }
}
