//! An audit finding: worker certificates were never renewed, so every worker would
//! be cut off a year after it enrolled. A real controller and a real worker over loopback: the
//! worker renews near its certificate's end over its session, the owner can force a new key at
//! any time (audit 35), and the old certificate stops working once the new one is in use.
//!
//! Waits follow the hub's events under a generous timeout; nothing sleeps to wait.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::hub::Hub;
use andaime_controller::serve::Peer;
use andaime_pki::{WorkerFiles, WorkerIdentity};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(30);

fn config(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.validated().unwrap()
}

async fn start(dir: &Path) -> (Controller, CancellationToken) {
    let shutdown = CancellationToken::new();
    (andaime_controller::start(config(dir), Env::default(), shutdown.clone()).await.unwrap(), shutdown)
}

/// Waits until `ok` holds, checking again after every hub event.
async fn until(hub: &Hub, what: &str, ok: impl AsyncFn(&Hub) -> bool) {
    let mut events = hub.subscribe();
    let wait = async {
        while !ok(hub).await {
            match events.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("the hub closed while waiting for {what}"),
            }
        }
    };
    tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

struct Panel {
    http: reqwest::Client,
    base: String,
    auth: String,
}

impl Panel {
    fn new(ctl: &Controller) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(ctl.ca_pem.as_bytes()).unwrap()])
            .build()
            .unwrap();
        Self {
            http,
            base: format!("https://127.0.0.1:{}", ctl.panel_addr.port()),
            auth: format!("Bearer {}", ctl.owner_token),
        }
    }

    async fn get(&self, path: &str) -> Value {
        let r = self.http.get(format!("{}{path}", self.base)).header("authorization", &self.auth).send().await.unwrap();
        assert!(r.status().is_success(), "GET {path}: {}", r.status());
        r.json().await.unwrap()
    }

    async fn post(&self, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut req = self.http.post(format!("{}{path}", self.base)).header("authorization", &self.auth);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let r = req.send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    async fn token(&self) -> String {
        let (_, t) = self.post("/api/tokens", Some(json!({"uses": 1, "ttl_hours": 1}))).await;
        t["token"].as_str().unwrap().to_owned()
    }

    async fn list(&self, worker: &str) -> Value {
        let body = json!({"tool": "list", "input": {}, "wait": true});
        let (status, done) = self.post(&format!("/api/workers/{worker}/exec"), Some(body)).await;
        assert_eq!(status, 200, "{done}");
        done
    }
}

fn worker_config(ctl: &Controller, dir: &Path, name: &str, token: &str) -> andaime_worker::WorkerConfig {
    andaime_worker::WorkerConfig {
        controller: format!("127.0.0.1:{}", ctl.worker_addr.port()),
        token: Some(token.to_owned()),
        data_dir: dir.join(name).join("data"),
        workspace: dir.join(name).join("workspace"),
        name: name.to_owned(),
        labels: vec![],
        slots: 2,
        services_port: 0,
    }
}

async fn enroll(
    ctl: &Controller,
    panel: &Panel,
    dir: &Path,
    name: &str,
) -> (andaime_worker::WorkerConfig, WorkerIdentity) {
    let token = panel.token().await;
    let wcfg = worker_config(ctl, dir, name, &token);
    let ex = andaime_worker::executor::Executor::new(&wcfg.data_dir, &wcfg.workspace).unwrap();
    let identity = andaime_worker::enroll(&wcfg, &token, &ex).await.unwrap();
    (wcfg, identity)
}

fn fingerprint(cert_pem: &str) -> String {
    andaime_pki::fingerprint(andaime_pki::cert_der_from_pem(cert_pem).unwrap().as_ref())
}

/// Who the controller takes a connection with this certificate for.
async fn holder(hub: &Hub, fingerprint: &str) -> Result<String, String> {
    hub.worker_of(&Peer {
        addr: "127.0.0.1:9".parse().unwrap(),
        cert_fingerprint: Some(fingerprint.to_owned()),
        cert_key: None,
    })
    .await
}

/// A worker certificate for `key_pem` from the controller's CA that ends in `days`: what a
/// worker holds 355 days after its last renewal.
fn certificate_ending_in(ctl: &Controller, key_pem: &str, worker_id: &str, days: i64) -> String {
    let ca_key = std::fs::read_to_string(ctl.data_dir.join(andaime_controller::PKI_DIR).join("ca.key")).unwrap();
    let issuer = rcgen::Issuer::from_ca_cert_pem(&ctl.ca_pem, rcgen::KeyPair::from_pem(&ca_key).unwrap()).unwrap();
    let mut p = rcgen::CertificateParams::default();
    p.distinguished_name.push(rcgen::DnType::CommonName, worker_id);
    p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    p.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    let now = time::OffsetDateTime::now_utc();
    p.not_before = now - time::Duration::days(365 - days);
    p.not_after = now + time::Duration::days(days);
    p.signed_by(&rcgen::KeyPair::from_pem(key_pem).unwrap(), &issuer).unwrap().pem()
}

async fn event_titles(ctl: &Controller) -> Vec<String> {
    ctl.store.recent_events(100).await.unwrap().into_iter().map(|e| e.title).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_renews_its_certificate_near_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let (wcfg, enrolled) = enroll(&ctl, &panel, dir.path(), "w").await;
    let files = WorkerFiles::in_dir(&wcfg.data_dir);

    // Its certificate ends in ten days: one the controller issued (and knows) for its key.
    let ending = certificate_ending_in(&ctl, &enrolled.key_pem, "w-01", 10);
    assert!(WorkerIdentity { cert_pem: ending.clone(), ..enrolled.clone() }.renewal_due());
    assert_eq!(
        ctl.store.record_renewal("w-01", &fingerprint(&enrolled.cert_pem), &fingerprint(&ending)).await.unwrap(),
        None
    );
    std::fs::write(&files.cert, &ending).unwrap();

    // It connects with it, sees the end coming, asks for a new certificate and switches to it.
    let worker = tokio::spawn(andaime_worker::run(wcfg.clone(), shutdown.clone()));
    let on_disk = || WorkerIdentity::load(&wcfg.data_dir).unwrap().unwrap();
    until(&ctl.hub, "the renewed certificate in use", async |h| {
        let current = ctl.store.worker("w-01").await.unwrap().unwrap().cert_fingerprint;
        let saved = on_disk();
        !saved.renewal_due()
            && fingerprint(&saved.cert_pem) == current
            // Removed one after the other: the certificate, then its key.
            && !files.next_cert.exists()
            && !files.next_key.exists()
            && h.live_workers().len() == 1
    })
    .await;

    let renewed = on_disk();
    assert_ne!(renewed.key_pem, enrolled.key_pem, "a new key");
    assert_eq!(andaime_pki::cert_common_name(&renewed.cert_pem).unwrap(), "w-01");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&files.key).unwrap().permissions().mode() & 0o777, 0o600);
    }
    // The old certificate is refused; the new one works.
    assert!(holder(&ctl.hub, &fingerprint(&ending)).await.unwrap_err().contains("does not belong"));
    assert_eq!(holder(&ctl.hub, &fingerprint(&renewed.cert_pem)).await, Ok("w-01".to_owned()));
    assert_eq!(panel.list("w-01").await["state"], "done");
    assert!(panel.get("/api/workers").await["enrolled"][0]["renewed_at"].is_number());

    // Recorded, and the switch looked like a reconnect, not the worker going away.
    let titles = event_titles(&ctl).await;
    assert!(titles.contains(&"Signed a new certificate for worker w-01".to_owned()), "{titles:?}");
    assert!(titles.contains(&"Worker w-01 switched to its new certificate".to_owned()), "{titles:?}");
    assert!(!titles.iter().any(|t| t.contains("went offline")), "{titles:?}");

    // Revoked, its certificate is refused as before, and the old one stays refused.
    let (status, _) = panel.post("/api/workers/w-01/revoke", None).await;
    assert_eq!(status, 200);
    assert!(holder(&ctl.hub, &fingerprint(&renewed.cert_pem)).await.unwrap_err().contains("revoked"));
    assert!(holder(&ctl.hub, &fingerprint(&ending)).await.is_err());

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
    tokio::time::timeout(PATIENCE, worker).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_rekeys_a_worker_and_its_old_key_stops_working() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let (wcfg, enrolled) = enroll(&ctl, &panel, dir.path(), "w").await;
    let worker = tokio::spawn(andaime_worker::run(wcfg.clone(), shutdown.clone()));
    until(&ctl.hub, "online", async |h| h.live_workers().len() == 1).await;
    let first = fingerprint(&enrolled.cert_pem);

    // A fresh certificate, but the owner wants a new key.
    let (status, r) = panel.post("/api/workers/w-01/rekey", None).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["switched"], true, "{r}");
    let second = r["fingerprint"].as_str().unwrap().to_owned();
    assert_ne!(second, first);
    assert!(holder(&ctl.hub, &first).await.unwrap_err().contains("does not belong"));
    let key_on_disk = || WorkerIdentity::load(&wcfg.data_dir).unwrap().unwrap().key_pem;
    until(&ctl.hub, "the new key on disk", async |_| key_on_disk() != enrolled.key_pem).await;

    // Again at once: the owner's request is not held to one renewal an hour.
    let (status, r) = panel.post("/api/workers/w-01/rekey", None).await;
    assert_eq!((status, &r["switched"]), (200, &json!(true)), "{r}");
    let third = r["fingerprint"].as_str().unwrap().to_owned();
    assert_ne!(third, second);
    assert!(holder(&ctl.hub, &second).await.is_err());
    assert_eq!(panel.list("w-01").await["state"], "done");

    // Unknown, offline and revoked workers.
    let (status, _) = panel.post("/api/workers/w-99/rekey", None).await;
    assert_eq!(status, 404);
    enroll(&ctl, &panel, dir.path(), "idle").await;
    let (status, body) = panel.post("/api/workers/w-02/rekey", None).await;
    assert_eq!(status, 400);
    assert!(body["error"].as_str().unwrap().contains("not connected"), "{body}");
    let (status, _) = panel.post("/api/workers/w-01/revoke", None).await;
    assert_eq!(status, 200);
    let (status, body) = panel.post("/api/workers/w-01/rekey", None).await;
    assert_eq!(status, 400);
    assert!(body["error"].as_str().unwrap().contains("revoked"), "{body}");
    assert!(holder(&ctl.hub, &third).await.unwrap_err().contains("revoked"));

    // Changes need the owner.
    let anonymous = panel.http.post(format!("{}/api/workers/w-02/rekey", panel.base)).send().await.unwrap();
    assert_eq!(anonymous.status(), 401);

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
    tokio::time::timeout(PATIENCE, worker).await.unwrap().unwrap().unwrap();
}
