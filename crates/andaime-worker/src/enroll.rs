//! Enrolling once with a token, which gives the worker its identity.

use crate::channel::{dial, recv_answer, send};
use crate::config::WorkerConfig;
use crate::executor::Executor;
use crate::{VERSION, WorkerError, caps};
use andaime_pki::WorkerIdentity;
use andaime_proto::{ControllerMsg, EnrollToken, PROTOCOL_VERSION, WorkerMsg};

/// Enrolls with `token` and saves the identity. The private key never leaves this machine.
///
/// # Errors
/// The token is invalid, the controller cannot be reached or refused, or the identity cannot
/// be saved.
pub async fn enroll(cfg: &WorkerConfig, token: &str, executor: &Executor) -> Result<WorkerIdentity, WorkerError> {
    let boot = caps::BootIdentity::new();
    enroll_with_boot(cfg, token, executor, &boot).await
}

pub(crate) async fn enroll_with_boot(
    cfg: &WorkerConfig,
    token: &str,
    executor: &Executor,
    boot: &caps::BootIdentity,
) -> Result<WorkerIdentity, WorkerError> {
    let token = EnrollToken::parse(token)?;
    let (key_pem, csr_pem) = andaime_pki::worker_csr(&cfg.name)?;
    let mut ws = dial(&cfg.controller, andaime_pki::enroll_client_config(&token.ca_fingerprint)?).await?;
    let sandbox = executor.sandboxes().probe().await;
    let repo_actions = executor.tool_names().iter().any(|t| t == "repo");
    let capabilities =
        caps::detect(&cfg.workspace, &cfg.labels, cfg.slots, executor.tool_names(), sandbox, boot, repo_actions);
    let hello = WorkerMsg::Enroll {
        protocol: PROTOCOL_VERSION,
        version: VERSION.into(),
        token: token.encode(),
        name: cfg.name.clone(),
        csr_pem,
        capabilities,
    };
    send(&mut ws, &hello).await?;
    let reply = recv_answer(&mut ws, "waiting for the enrollment answer").await;
    if let Err(e) = ws.close(None).await {
        tracing::debug!(error = %e, "closing the enrollment connection");
    }
    match reply? {
        ControllerMsg::Enrolled { worker_id, cert_pem, ca_pem } => {
            if andaime_pki::fingerprint(andaime_pki::cert_der_from_pem(&ca_pem)?.as_ref()) != token.ca_fingerprint {
                return Err(WorkerError::CaMismatch);
            }
            let id = WorkerIdentity { worker_id, key_pem, cert_pem, ca_pem };
            id.save(&cfg.data_dir)?;
            tracing::info!(worker_id = %id.worker_id, "enrolled");
            Ok(id)
        }
        ControllerMsg::Refused { reason } => Err(WorkerError::Refused(reason)),
        _ => Err(WorkerError::Unexpected("not an enrollment answer")),
    }
}
