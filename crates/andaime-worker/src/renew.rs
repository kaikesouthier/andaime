//! Keeping the worker's certificate fresh (see `andaime_proto`'s module docs).
//!
//! At connect and once a day a session checks whether the certificate ends within
//! [`andaime_pki::RENEW_BEFORE_DAYS`]; the controller may also ask for a new key at once
//! ([`ControllerMsg::Rekey`](andaime_proto::ControllerMsg::Rekey)). The worker then makes a new
//! key, which never leaves it, and sends a signing request ([`Renewer`]). The certificate that
//! comes back is checked, saved beside the current pair, and used for the next connection; only
//! once the controller has accepted it does it replace the current pair on disk
//! ([`Identities`]). If the controller refuses it, the worker goes back to the current pair.

use andaime_pki::{PkiError, WorkerIdentity};
use andaime_proto::WorkerMsg;
use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

/// How often a session checks whether the certificate is due for renewal.
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
/// Requests kept waiting for their answers, at most: the newest. Two, so the answer to a
/// request still counts when the controller's `Rekey` crossed it.
const MAX_PENDING: usize = 2;
/// A request unanswered this long (an older controller ignores it) no longer holds back the
/// daily check.
const ANSWER_WITHIN: Duration = Duration::from_secs(3600);

/// The worker's current identity, and a renewed one the controller has not accepted yet.
pub(crate) struct Identities {
    pub(crate) current: WorkerIdentity,
    pub(crate) next: Option<WorkerIdentity>,
}

impl Identities {
    /// The identity in `dir` and a renewed one saved there, if any.
    pub(crate) fn load(dir: &Path, current: WorkerIdentity) -> Result<Self, PkiError> {
        Ok(Self { current, next: WorkerIdentity::load_next(dir)? })
    }

    /// What to connect with: the renewed identity while there is one.
    pub(crate) fn active(&self) -> &WorkerIdentity {
        self.next.as_ref().unwrap_or(&self.current)
    }

    /// Saves a renewed identity beside the current one; the next connection uses it.
    pub(crate) fn stage(&mut self, next: WorkerIdentity, dir: &Path) -> Result<(), PkiError> {
        next.save_next(dir)?;
        self.next = Some(next);
        Ok(())
    }

    /// The controller accepted the active identity. A renewed one becomes the current one, on
    /// disk too, and the old pair is gone. Returns whether it did.
    pub(crate) fn accepted(&mut self, dir: &Path) -> Result<bool, PkiError> {
        let Some(next) = &self.next else { return Ok(false) };
        next.make_current(dir)?;
        if let Some(next) = self.next.take() {
            self.current = next;
        }
        Ok(true)
    }

    /// The controller refused the renewed identity: back to the current one.
    pub(crate) fn refused_next(&mut self, dir: &Path) {
        self.next = None;
        if let Err(e) = WorkerIdentity::discard_next(dir) {
            tracing::warn!(error = %e, "could not remove the refused certificate");
        }
    }
}

/// A request waiting for the controller's answer. Holds the new private key: never printed.
struct Pending {
    key_pem: String,
    asked: Instant,
}

/// A session's renewal requests and the new keys they wait with.
#[derive(Default)]
pub(crate) struct Renewer {
    pending: VecDeque<Pending>,
}

impl Renewer {
    /// Starts a renewal: a new key, kept here, and the request to send.
    pub(crate) fn request(&mut self, name: &str) -> Result<WorkerMsg, PkiError> {
        let (key_pem, csr_pem) = andaime_pki::worker_csr(name)?;
        if self.pending.len() >= MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back(Pending { key_pem, asked: Instant::now() });
        Ok(WorkerMsg::Renew { csr_pem })
    }

    /// Whether a request sent within the last hour still waits for its answer.
    pub(crate) fn waiting(&self) -> bool {
        self.pending.iter().any(|p| p.asked.elapsed() < ANSWER_WITHIN)
    }

    /// The controller's certificate for a waiting request: the renewed identity, once checked
    /// against that request's key, this worker's id and its CA. The other requests are dropped.
    pub(crate) fn renewed(&mut self, current: &WorkerIdentity, cert_pem: &str) -> Result<WorkerIdentity, PkiError> {
        let mut problem = PkiError::BadCert("no renewal was asked for".into());
        for pending in &self.pending {
            match current.renewed(pending.key_pem.clone(), cert_pem.to_owned()) {
                Ok(next) => {
                    self.pending.clear();
                    return Ok(next);
                }
                Err(e) => problem = e,
            }
        }
        Err(problem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_pki::{Ca, WorkerFiles};

    fn enrolled(ca: &Ca, dir: &Path) -> WorkerIdentity {
        let (key_pem, csr) = andaime_pki::worker_csr("w").unwrap();
        let cert_pem = ca.sign_worker_csr(&csr, "w-01").unwrap();
        let id = WorkerIdentity { worker_id: "w-01".into(), key_pem, cert_pem, ca_pem: ca.cert_pem().to_owned() };
        id.save(dir).unwrap();
        id
    }

    fn answer(ca: &Ca, request: &WorkerMsg) -> String {
        let WorkerMsg::Renew { csr_pem } = request else { panic!("a renewal request") };
        ca.sign_worker_csr(csr_pem, "w-01").unwrap()
    }

    #[test]
    fn a_renewal_is_used_next_and_replaces_the_old_pair_once_accepted() {
        andaime_pki::install_default_provider();
        let dir = tempfile::tempdir().unwrap();
        let ca = Ca::generate().unwrap();
        let first = enrolled(&ca, dir.path());
        let mut ids = Identities::load(dir.path(), first.clone()).unwrap();
        assert!(ids.next.is_none());

        let mut renewer = Renewer::default();
        let request = renewer.request("w").unwrap();
        let next = renewer.renewed(&ids.current, &answer(&ca, &request)).unwrap();
        ids.stage(next.clone(), dir.path()).unwrap();
        assert_eq!(ids.active().cert_pem, next.cert_pem);
        assert_eq!(ids.current.cert_pem, first.cert_pem, "the old pair stays until the new one is accepted");

        // A restart before the controller accepted it finds it again.
        let again = Identities::load(dir.path(), WorkerIdentity::load(dir.path()).unwrap().unwrap()).unwrap();
        assert_eq!(again.active().cert_pem, next.cert_pem);

        assert!(ids.accepted(dir.path()).unwrap());
        assert!(!ids.accepted(dir.path()).unwrap(), "once");
        assert!(ids.next.is_none());
        assert_eq!(ids.current.key_pem, next.key_pem);
        assert_eq!(WorkerIdentity::load(dir.path()).unwrap().unwrap().cert_pem, next.cert_pem);
        let f = WorkerFiles::in_dir(dir.path());
        assert!(!f.next_key.exists() && !f.next_cert.exists());
    }

    #[test]
    fn a_refused_renewal_goes_back_to_the_current_pair() {
        let dir = tempfile::tempdir().unwrap();
        let ca = Ca::generate().unwrap();
        let first = enrolled(&ca, dir.path());
        let mut ids = Identities::load(dir.path(), first.clone()).unwrap();
        let mut renewer = Renewer::default();
        let request = renewer.request("w").unwrap();
        ids.stage(renewer.renewed(&ids.current, &answer(&ca, &request)).unwrap(), dir.path()).unwrap();
        ids.refused_next(dir.path());
        assert_eq!(ids.active().cert_pem, first.cert_pem);
        assert!(WorkerIdentity::load_next(dir.path()).unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn only_answers_to_waiting_requests_are_taken() {
        andaime_pki::install_default_provider();
        let dir = tempfile::tempdir().unwrap();
        let ca = Ca::generate().unwrap();
        let current = enrolled(&ca, dir.path());
        let mut renewer = Renewer::default();
        assert!(!renewer.waiting());
        let (_, csr) = andaime_pki::worker_csr("w").unwrap();
        let unasked = ca.sign_worker_csr(&csr, "w-01").unwrap();
        assert!(renewer.renewed(&current, &unasked).unwrap_err().to_string().contains("no renewal was asked"));

        // Three requests: the oldest is forgotten, the two newest are both answered.
        let oldest = renewer.request("w").unwrap();
        let crossed = renewer.request("w").unwrap();
        let newest = renewer.request("w").unwrap();
        assert!(renewer.waiting());
        assert!(renewer.renewed(&current, &answer(&ca, &oldest)).is_err());
        let next = renewer.renewed(&current, &answer(&ca, &crossed)).unwrap();
        assert_eq!(next.worker_id, "w-01");
        assert!(!renewer.waiting(), "one answer settles them all");
        assert!(renewer.renewed(&current, &answer(&ca, &newest)).is_err());

        // A request nobody answers holds back the daily check for an hour only.
        renewer.request("w").unwrap();
        tokio::time::advance(ANSWER_WITHIN).await;
        assert!(!renewer.waiting());
    }
}
