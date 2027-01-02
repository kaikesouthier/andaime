//! Worker certificate renewal, the hub's side (see `andaime_proto`'s module docs).
//!
//! A worker asks over its authenticated session ([`WorkerMsg::Renew`]). The hub signs the
//! request for the session's own worker id, whatever the request names, and records the new
//! certificate beside the current one. The worker reconnects with it, and that session makes it
//! the current one ([`Hub::switch_if_renewed`]): from then on the old certificate is refused.
//! Each worker gets one renewal an hour, plus one whenever the owner asks ([`Hub::rekey`]).
//!
//! [`WorkerMsg::Renew`]: andaime_proto::WorkerMsg::Renew

use super::{Hub, HubError, HubEvent, SEND_TIMEOUT};
use crate::serve::Peer;
use andaime_proto::ControllerMsg;
use andaime_store::{Level, NewEvent};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

/// A worker gets at most one renewal this often, unless the owner asks for one.
pub(super) const RENEW_EVERY: Duration = Duration::from_secs(3600);

/// Which renewals the hub allows: when each worker last had one, and which workers the owner
/// asked to renew. Both hold at most one entry per worker.
#[derive(Default)]
pub(super) struct Renewals {
    state: Mutex<RenewalState>,
}

#[derive(Default)]
struct RenewalState {
    last: HashMap<String, Instant>,
    asked: HashSet<String>,
}

impl Renewals {
    /// Takes a renewal for `worker_id` at `now` if it may have one: the owner asked for it, or
    /// its last one was at least [`RENEW_EVERY`] ago. Returns whether the owner asked, or how
    /// long until it may.
    fn take(&self, worker_id: &str, now: Instant) -> Result<bool, Duration> {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        s.last.retain(|_, at| now.saturating_duration_since(*at) < RENEW_EVERY);
        let asked = s.asked.remove(worker_id);
        if !asked && let Some(at) = s.last.get(worker_id) {
            return Err(RENEW_EVERY.saturating_sub(now.saturating_duration_since(*at)));
        }
        s.last.insert(worker_id.to_owned(), now);
        Ok(asked)
    }

    /// The owner asked `worker_id` to renew now: its next renewal is not limited.
    fn ask(&self, worker_id: &str) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).asked.insert(worker_id.to_owned());
    }
}

/// How a rekey went.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Rekeyed {
    /// The worker connected with its new certificate in time: its old one is refused.
    pub switched: bool,
    /// The worker's current certificate's fingerprint: the new one if it switched.
    pub fingerprint: String,
}

impl Hub {
    /// Asks a connected worker to make a new key and renew its certificate now, whatever the
    /// certificate's end: the owner rotates a key that may have been exposed. Waits up to `wait`
    /// for the worker to connect with the new certificate, after which the old one is refused.
    ///
    /// # Errors
    /// There is no such worker, it was revoked, it is not connected, it runs a version that
    /// cannot renew, or the store failed.
    pub async fn rekey(&self, worker_id: &str, wait: Duration) -> Result<Rekeyed, HubError> {
        let Some(worker) = self.store.worker(worker_id).await? else {
            return Err(HubError::NoSuchWorker(worker_id.to_owned()));
        };
        if worker.revoked {
            return Err(HubError::Revoked(worker_id.to_owned()));
        }
        // Subscribed before asking, so the switch cannot slip by unseen.
        let mut events = self.subscribe();
        let conn = self.conns().get(worker_id).and_then(|c| Some((c.tx.clone()?, c.capabilities.cert_renewal)));
        let tx = match conn {
            None => return Err(HubError::NotConnected(worker_id.to_owned())),
            Some((_, false)) => return Err(HubError::CannotRenew(worker_id.to_owned())),
            Some((tx, true)) => tx,
        };
        self.renewals.ask(worker_id);
        if tx.send_timeout(ControllerMsg::Rekey, SEND_TIMEOUT).await.is_err() {
            self.drop_connection(worker_id);
            return Err(HubError::NotConnected(worker_id.to_owned()));
        }
        tracing::info!(worker = %worker_id, "asked the worker for a new key");
        let deadline = Instant::now() + wait;
        loop {
            let current = self.store.worker(worker_id).await?.map(|w| w.cert_fingerprint).unwrap_or_default();
            if current != worker.cert_fingerprint {
                return Ok(Rekeyed { switched: true, fingerprint: current });
            }
            // A switch is announced as a change of the workers; anything else is not looked at.
            loop {
                match tokio::time::timeout_at(deadline, events.recv()).await {
                    Err(_) | Ok(Err(RecvError::Closed)) => {
                        return Ok(Rekeyed { switched: false, fingerprint: current });
                    }
                    Ok(Ok(HubEvent::Workers) | Err(RecvError::Lagged(_))) => break,
                    Ok(Ok(_)) => {}
                }
            }
        }
    }

    /// Answers a worker's renewal request on its session. The certificate is signed for
    /// `worker_id`, the session's own, whatever the request names, and only for a new key, a
    /// worker that is not revoked, and not more often than [`RENEW_EVERY`] unless the owner
    /// asked. Each signing is logged and recorded as an event.
    pub(super) async fn renew(&self, worker_id: &str, peer: &Peer, csr_pem: &str) -> ControllerMsg {
        let refuse = |reason: String| {
            tracing::warn!(%reason, "refused to renew the worker's certificate");
            ControllerMsg::RenewRefused { reason }
        };
        let Some(current) = &peer.cert_fingerprint else {
            return refuse("a worker certificate is required".into());
        };
        let asked = match self.renewals.take(worker_id, Instant::now()) {
            Ok(asked) => asked,
            Err(wait) => {
                let minutes = wait.as_secs().div_ceil(60).max(1);
                return refuse(format!("one renewal an hour: try again in {minutes} min"));
            }
        };
        let Ok(key) = andaime_pki::csr_key_id(csr_pem) else {
            return refuse("the certificate signing request is not valid".into());
        };
        if peer.cert_key.as_deref() == Some(key.as_str()) {
            return refuse("the request is for the current key: make a new one".into());
        }
        let signed = self.ca.sign_worker_csr(csr_pem, worker_id).and_then(|pem| {
            let der = andaime_pki::cert_der_from_pem(&pem)?;
            Ok((andaime_pki::fingerprint(der.as_ref()), pem))
        });
        let (fingerprint, cert_pem) = match signed {
            Ok(signed) => signed,
            Err(e) => {
                tracing::warn!(error = %e, "could not sign a renewal request");
                return refuse("the certificate signing request is not valid".into());
            }
        };
        match self.store.record_renewal(worker_id, current, &fingerprint).await {
            Ok(None) => {}
            Ok(Some(problem)) => return refuse(problem.describe().into()),
            Err(e) => {
                tracing::error!(error = %e, "could not record a renewed certificate");
                return refuse("the controller could not record the new certificate".into());
            }
        }
        let ends = andaime_pki::not_after(&cert_pem).map(|t| t.date().to_string()).unwrap_or_default();
        tracing::info!(%fingerprint, owner_asked = asked, %ends, "signed a renewed worker certificate");
        let why = if asked { "The owner asked for a new key" } else { "Its certificate ends soon" };
        self.event(NewEvent {
            level: Level::Info,
            kind: "worker",
            subject: worker_id.to_owned(),
            title: format!("Signed a new certificate for worker {worker_id}"),
            detail: format!(
                "{why}. The new one, for a new key, is valid until {ends}; the current one works until the \
                 worker connects with it."
            ),
            link: "fleet",
        })
        .await;
        ControllerMsg::Renewed { cert_pem }
    }

    /// A session presented a renewed certificate: it becomes the worker's current one, and the
    /// old one is refused from now on.
    pub(super) async fn switch_if_renewed(&self, worker_id: &str, peer: &Peer) {
        let Some(fingerprint) = &peer.cert_fingerprint else { return };
        match self.store.switch_to_renewed(worker_id, fingerprint).await {
            Ok(false) => {}
            Ok(true) => {
                tracing::info!(worker = %worker_id, %fingerprint, "the worker switched to its renewed certificate");
                self.event(NewEvent {
                    level: Level::Info,
                    kind: "worker",
                    subject: worker_id.to_owned(),
                    title: format!("Worker {worker_id} switched to its new certificate"),
                    detail: "Its old certificate and key are refused from now on.".into(),
                    link: "fleet",
                })
                .await;
                self.emit(HubEvent::Workers);
            }
            Err(e) => tracing::warn!(error = %e, "could not switch the worker to its renewed certificate"),
        }
    }

    /// Sends `msg` on session `conn_id` of `worker_id` if it is still the worker's, and drops a
    /// session that does not take it in time.
    pub(super) async fn answer(&self, worker_id: &str, conn_id: u64, msg: ControllerMsg) {
        let tx = self.conns().get(worker_id).filter(|c| c.conn_id == conn_id).and_then(|c| c.tx.clone());
        if let Some(tx) = tx
            && tx.send_timeout(msg, SEND_TIMEOUT).await.is_err()
        {
            self.drop_connection_if(worker_id, conn_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Conn;
    use super::*;
    use andaime_pki::Ca;
    use andaime_proto::{Capabilities, Load};
    use andaime_store::Store;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    /// A hub with workers `w-01` and `w-02`, whose certificates have the fingerprints `fp-w-01`
    /// and `fp-w-02`.
    async fn hub(dir: &std::path::Path) -> Arc<Hub> {
        let store = Store::open(&dir.join("t.db")).await.unwrap();
        for name in ["a", "b"] {
            let token = format!("t-{name}");
            let new = andaime_store::NewToken {
                id: &token,
                secret: "s",
                label: "",
                max_uses: 1,
                ttl: Duration::from_secs(60),
            };
            store.create_token(new).await.unwrap();
            let req = andaime_store::Enrollment {
                token_id: token.clone(),
                secret: "s".into(),
                name: name.into(),
                capabilities: serde_json::json!({}),
            };
            store.enroll_worker(req, |id| Ok(("cert".into(), format!("fp-{id}")))).await.unwrap();
        }
        Hub::new(store, Arc::new(Ca::generate().unwrap()), Duration::from_secs(10), CancellationToken::new())
    }

    fn peer(fingerprint: &str) -> Peer {
        Peer {
            addr: "127.0.0.1:9".parse().unwrap(),
            cert_fingerprint: Some(fingerprint.to_owned()),
            cert_key: Some("the-current-key".into()),
        }
    }

    fn renewed(answer: ControllerMsg) -> String {
        match answer {
            ControllerMsg::Renewed { cert_pem } => cert_pem,
            other => panic!("not renewed: {other:?}"),
        }
    }

    fn refused(answer: ControllerMsg) -> String {
        match answer {
            ControllerMsg::RenewRefused { reason } => reason,
            other => panic!("not refused: {other:?}"),
        }
    }

    fn fingerprint(cert_pem: &str) -> String {
        andaime_pki::fingerprint(andaime_pki::cert_der_from_pem(cert_pem).unwrap().as_ref())
    }

    /// Puts a live connection for `worker_id` in the hub, as a session does.
    fn connect(hub: &Hub, worker_id: &str, cert_renewal: bool) -> mpsc::Receiver<ControllerMsg> {
        let (tx, rx) = mpsc::channel(8);
        let now = Instant::now();
        let conn = Conn {
            conn_id: 7,
            tx: Some(tx),
            cancel: tokio_util::sync::CancellationToken::new(),
            name: worker_id.to_owned(),
            address: "127.0.0.1:9".into(),
            connected: now,
            last_seen: now,
            silent: false,
            draining: false,
            capabilities: Capabilities { cert_renewal, ..Capabilities::default() },
            load: Load::default(),
            short_since: None,
        };
        hub.conns().insert(worker_id.to_owned(), conn);
        rx
    }

    #[test]
    fn renewals_are_one_an_hour_per_worker_unless_the_owner_asks() {
        let r = Renewals::default();
        let t0 = Instant::now();
        assert_eq!(r.take("w-01", t0), Ok(false));
        assert_eq!(r.take("w-01", t0 + Duration::from_secs(60)), Err(RENEW_EVERY - Duration::from_secs(60)));
        assert_eq!(r.take("w-02", t0 + Duration::from_secs(60)), Ok(false), "each worker has its own");
        r.ask("w-01");
        assert_eq!(r.take("w-01", t0 + Duration::from_secs(120)), Ok(true), "the owner asked");
        assert!(r.take("w-01", t0 + Duration::from_secs(180)).is_err(), "once");
        assert_eq!(r.take("w-01", t0 + Duration::from_secs(120) + RENEW_EVERY), Ok(false));
        // Entries an hour old are forgotten: the table holds no more than the workers renewing.
        assert_eq!(r.state.lock().unwrap().last.len(), 1);
    }

    #[tokio::test]
    async fn a_renewal_is_signed_for_the_sessions_worker_whatever_the_request_names() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path()).await;
        // w-01 asks for a certificate naming w-02.
        let (_, csr) = andaime_pki::worker_csr("w-02").unwrap();
        let cert = renewed(hub.renew("w-01", &peer("fp-w-01"), &csr).await);
        assert_eq!(andaime_pki::cert_common_name(&cert).unwrap(), "w-01");
        let fp = fingerprint(&cert);
        assert_eq!(hub.store.worker_by_fingerprint(&fp).await.unwrap().unwrap().id, "w-01");
        assert_eq!(hub.store.worker("w-02").await.unwrap().unwrap().cert_fingerprint, "fp-w-02");
        // Accepted beside the current one until it is used, then alone.
        assert_eq!(hub.worker_of(&peer(&fp)).await, Ok("w-01".to_owned()));
        assert_eq!(hub.worker_of(&peer("fp-w-01")).await, Ok("w-01".to_owned()));
        assert_eq!(hub.admit(andaime_proto::PROTOCOL_VERSION, &peer(&fp)).await, Ok("w-01".to_owned()));
        assert!(hub.worker_of(&peer("fp-w-01")).await.unwrap_err().contains("does not belong"));
        // The renewal and the switch are events.
        let titles: Vec<String> = hub.store.recent_events(10).await.unwrap().into_iter().map(|e| e.title).collect();
        assert!(titles.iter().any(|t| t == "Signed a new certificate for worker w-01"), "{titles:?}");
        assert!(titles.iter().any(|t| t == "Worker w-01 switched to its new certificate"), "{titles:?}");
        hub.store.close().await;
    }

    #[tokio::test]
    async fn a_revoked_worker_cannot_renew_and_none_of_its_certificates_work() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path()).await;
        let (_, csr) = andaime_pki::worker_csr("w").unwrap();
        let fp = fingerprint(&renewed(hub.renew("w-01", &peer("fp-w-01"), &csr).await));
        assert!(hub.revoke("w-01").await.unwrap());
        hub.renewals.ask("w-01");
        let (_, csr) = andaime_pki::worker_csr("w").unwrap();
        assert!(refused(hub.renew("w-01", &peer("fp-w-01"), &csr).await).contains("revoked"));
        for cert in ["fp-w-01", fp.as_str()] {
            assert!(hub.worker_of(&peer(cert)).await.unwrap_err().contains("revoked"), "{cert}");
            assert!(hub.admit(andaime_proto::PROTOCOL_VERSION, &peer(cert)).await.is_err());
        }
        assert!(matches!(hub.rekey("w-01", Duration::ZERO).await, Err(HubError::Revoked(_))));
        hub.store.close().await;
    }

    #[tokio::test]
    async fn renewals_are_limited_and_must_bring_a_new_key() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path()).await;
        // The current key again.
        let (_, csr) = andaime_pki::worker_csr("w").unwrap();
        let mine = Peer { cert_key: Some(andaime_pki::csr_key_id(&csr).unwrap()), ..peer("fp-w-01") };
        assert!(refused(hub.renew("w-01", &mine, &csr).await).contains("current key"));
        // Not a request at all.
        hub.renewals.ask("w-01");
        assert!(refused(hub.renew("w-01", &peer("fp-w-01"), "garbage").await).contains("not valid"));
        // One an hour.
        hub.renewals.ask("w-01");
        renewed(hub.renew("w-01", &peer("fp-w-01"), &csr).await);
        let (_, csr) = andaime_pki::worker_csr("w").unwrap();
        assert!(refused(hub.renew("w-01", &peer("fp-w-01"), &csr).await).contains("one renewal an hour"));
        hub.store.close().await;
    }

    #[tokio::test]
    async fn a_rekey_asks_a_connected_worker_that_can_renew() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path()).await;
        assert!(matches!(hub.rekey("w-99", Duration::ZERO).await, Err(HubError::NoSuchWorker(_))));
        assert!(matches!(hub.rekey("w-01", Duration::ZERO).await, Err(HubError::NotConnected(_))));
        let _old = connect(&hub, "w-02", false);
        assert!(matches!(hub.rekey("w-02", Duration::ZERO).await, Err(HubError::CannotRenew(_))));

        let mut rx = connect(&hub, "w-01", true);
        let (_, csr) = andaime_pki::worker_csr("w").unwrap();
        renewed(hub.renew("w-01", &peer("fp-w-01"), &csr).await);
        // Within the hour, but the owner asks: the worker hears it and may renew again.
        let r = hub.rekey("w-01", Duration::ZERO).await.unwrap();
        assert_eq!(r, Rekeyed { switched: false, fingerprint: "fp-w-01".into() });
        assert_eq!(rx.recv().await, Some(ControllerMsg::Rekey));
        let (_, csr) = andaime_pki::worker_csr("w").unwrap();
        let fp = fingerprint(&renewed(hub.renew("w-01", &peer("fp-w-01"), &csr).await));

        // Answered on the session that asked, and only that one.
        hub.answer("w-01", 7, ControllerMsg::Rekey).await;
        hub.answer("w-01", 8, ControllerMsg::Drain).await;
        assert_eq!(rx.try_recv().ok(), Some(ControllerMsg::Rekey));
        assert!(rx.try_recv().is_err());

        // Once the worker connects with the new certificate, the rekey reports the switch.
        let waiting = tokio::spawn({
            let hub = Arc::clone(&hub);
            async move { hub.rekey("w-01", Duration::from_secs(30)).await }
        });
        assert_eq!(rx.recv().await, Some(ControllerMsg::Rekey));
        hub.switch_if_renewed("w-01", &peer(&fp)).await;
        let r = waiting.await.unwrap().unwrap();
        assert_eq!(r, Rekeyed { switched: true, fingerprint: fp });
        hub.store.close().await;
    }
}
