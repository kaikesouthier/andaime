//! Worker enrollment and certificate admission.

use super::{Hub, HubEvent, clean_name};
use crate::serve::Peer;
use andaime_proto::{Capabilities, ControllerMsg, EnrollToken, PROTOCOL_VERSION};
use andaime_store::{EnrollOutcome, Enrollment, Level, NewEvent, StoreError, TokenProblem};
use std::net::IpAddr;
use std::sync::{Arc, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Refused enrollments from one address since its last event.
#[derive(Clone, Copy)]
pub(super) struct Refusals {
    last_event: Instant,
    quiet: u32,
}

/// An address gets one refused-enrollment event per this long; the rest are counted into it.
const REFUSAL_EVENT_EVERY: Duration = Duration::from_secs(600);
/// Addresses remembered for that.
const MAX_REFUSAL_ADDRESSES: usize = 1024;

impl Hub {
    /// Checks a session's certificate and protocol. Returns the worker id, or why it is refused.
    /// A session with a renewed certificate makes it the worker's current one.
    pub(super) async fn admit(&self, protocol: u32, peer: &Peer) -> Result<String, String> {
        let worker = self.worker_of(peer).await?;
        if protocol != PROTOCOL_VERSION {
            return Err(format!("protocol {protocol} is not supported (the controller speaks {PROTOCOL_VERSION})"));
        }
        self.switch_if_renewed(&worker, peer).await;
        Ok(worker)
    }

    /// The worker a connection's certificate belongs to, unless it was revoked.
    ///
    /// # Errors
    /// Why the connection is not a worker's, in words for the caller.
    pub async fn worker_of(&self, peer: &Peer) -> Result<String, String> {
        let Some(fp) = &peer.cert_fingerprint else {
            return Err("a worker certificate is required".into());
        };
        let worker = match self.store.worker_by_fingerprint(fp).await {
            Ok(Some(w)) if !w.revoked => w,
            Ok(Some(w)) => {
                tracing::warn!(worker = %w.id, "a revoked worker tried to connect");
                return Err("this worker was revoked".into());
            }
            Ok(None) => return Err("this certificate does not belong to a worker".into()),
            Err(e) => {
                tracing::error!(error = %e, "could not look up a worker");
                return Err("the controller could not check the certificate".into());
            }
        };
        Ok(worker.id)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn enroll(
        &self,
        protocol: u32,
        version: &str,
        token: &str,
        name: &str,
        csr_pem: String,
        caps: &Capabilities,
        peer: &Peer,
    ) -> ControllerMsg {
        let refuse = |reason: &str| ControllerMsg::Refused { reason: reason.to_owned() };
        if protocol != PROTOCOL_VERSION {
            return refuse(&format!("protocol {protocol} is not supported (the controller speaks {PROTOCOL_VERSION})"));
        }
        let ip = peer.addr.ip();
        if let Err(wait) = self.enroll_gate.check(ip, Instant::now()) {
            tracing::debug!(%ip, "an enrollment while this address is held back");
            return refuse(&format!(
                "too many failed enrollments from this address; try again in {} s",
                wait.as_secs().max(1)
            ));
        }
        let Ok(token) = EnrollToken::parse(token) else {
            self.enroll_gate.failed(ip, Instant::now());
            return refuse("that is not an enrollment token");
        };
        if token.ca_fingerprint != self.ca.fingerprint() {
            return refuse("the token belongs to another controller");
        }
        let name = clean_name(name, caps);
        let Ok(capabilities) = serde_json::to_value(caps) else {
            tracing::error!(name = %name, "could not encode the capabilities of an enrolling worker");
            return refuse("unreadable capabilities");
        };
        let request = Enrollment { token_id: token.id.clone(), secret: token.secret, name: name.clone(), capabilities };
        let ca = Arc::clone(&self.ca);
        let sign = move |worker_id: &str| {
            let cert_pem = ca.sign_worker_csr(&csr_pem, worker_id).map_err(|e| e.to_string())?;
            let der = andaime_pki::cert_der_from_pem(&cert_pem).map_err(|e| e.to_string())?;
            Ok((cert_pem, andaime_pki::fingerprint(der.as_ref())))
        };
        match self.store.enroll_worker(request, sign).await {
            Ok(EnrollOutcome::Enrolled { worker_id, cert_pem }) => {
                tracing::info!(worker = %worker_id, %name, version, "worker enrolled");
                if !version.is_empty()
                    && let Err(e) = self.store.set_worker_version(&worker_id, version).await
                {
                    tracing::warn!(worker = %worker_id, error = %e, "could not record a worker's version");
                }
                self.event(NewEvent {
                    level: Level::Info,
                    kind: "enroll",
                    subject: worker_id.clone(),
                    title: format!("Worker {worker_id} ({name}) enrolled"),
                    detail: format!(
                        "{} cores, {} MB, {} isolation, from {}",
                        caps.cpus,
                        caps.memory_mb,
                        caps.isolation,
                        peer.addr.ip()
                    ),
                    link: "fleet",
                })
                .await;
                self.emit(HubEvent::Workers);
                ControllerMsg::Enrolled { worker_id, cert_pem, ca_pem: self.ca.cert_pem().to_owned() }
            }
            Ok(EnrollOutcome::Refused(problem)) => {
                self.enroll_gate.failed(ip, Instant::now());
                if let Some(quiet) = self.refusal_event_due(ip) {
                    tracing::warn!(token = %token.id, problem = problem.describe(), quiet, "enrollment refused");
                    let more = if quiet > 0 {
                        format!(" ({quiet} more refused since the last notice)")
                    } else {
                        String::new()
                    };
                    self.event(NewEvent {
                        level: Level::Warn,
                        kind: "enroll",
                        subject: token.id,
                        title: format!("Refused a worker enrollment from {ip}"),
                        detail: format!("{}{more}", problem.describe()),
                        link: "fleet",
                    })
                    .await;
                } else {
                    tracing::debug!(token = %token.id, problem = problem.describe(), "enrollment refused");
                }
                refuse(match problem {
                    TokenProblem::Expired => "the token has expired",
                    TokenProblem::UsedUp => "the token has no uses left",
                    TokenProblem::Revoked => "the token was revoked",
                    TokenProblem::Unknown | TokenProblem::WrongSecret => "the token is not valid",
                })
            }
            Err(StoreError::Sign(e)) => {
                tracing::warn!(error = %e, "an enrollment with a bad certificate signing request");
                refuse("the certificate signing request is not valid")
            }
            Err(e) => {
                tracing::error!(error = %e, "enrollment failed");
                refuse("the controller could not register the worker")
            }
        }
    }

    /// Whether a refused enrollment from `ip` gets an event now; if so, how many went quietly
    /// since the last one. Otherwise counts it.
    fn refusal_event_due(&self, ip: IpAddr) -> Option<u32> {
        let now = Instant::now();
        let mut table = self.refusals.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(r) = table.get_mut(&ip) {
            if now.saturating_duration_since(r.last_event) < REFUSAL_EVENT_EVERY {
                r.quiet = r.quiet.saturating_add(1);
                return None;
            }
            let quiet = r.quiet;
            *r = Refusals { last_event: now, quiet: 0 };
            return Some(quiet);
        }
        if table.len() >= MAX_REFUSAL_ADDRESSES {
            table.retain(|_, r| now.saturating_duration_since(r.last_event) < REFUSAL_EVENT_EVERY);
            if table.len() >= MAX_REFUSAL_ADDRESSES {
                // Flooded from many addresses: stay quiet rather than grow.
                return None;
            }
        }
        table.insert(ip, Refusals { last_event: now, quiet: 0 });
        Some(0)
    }
}
