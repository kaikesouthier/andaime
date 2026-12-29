//! A hub with one enrolled worker, and fake connections, for the controller's tests.

use super::*;
use andaime_core::ToolOutput;
use std::sync::atomic::Ordering;

/// A hub over a fresh store in `dir`, with one enrolled worker (not connected): its id.
pub(crate) async fn hub_with_worker(dir: &std::path::Path) -> (Arc<Hub>, String) {
    let store = Store::open(&dir.join("t.db")).await.unwrap();
    let worker_id = enroll(&store).await;
    let ca = Arc::new(Ca::generate().unwrap());
    (Hub::new(store, ca, Duration::from_secs(10), CancellationToken::new()), worker_id)
}

/// Enrolls a worker in `store`: its id.
pub(crate) async fn enroll(store: &Store) -> String {
    enroll_as(store, "a").await
}

/// Enrolls a worker called `name` in `store`: its id.
pub(crate) async fn enroll_as(store: &Store, name: &str) -> String {
    let token = format!("t-{name}");
    let new =
        andaime_store::NewToken { id: &token, secret: "s3cret", label: "", max_uses: 1, ttl: Duration::from_secs(60) };
    store.create_token(new).await.unwrap();
    let req = andaime_store::Enrollment {
        token_id: token.clone(),
        secret: "s3cret".into(),
        name: name.into(),
        capabilities: serde_json::json!({}),
    };
    let outcome = store.enroll_worker(req, |id| Ok(("cert".into(), format!("fp-{id}")))).await.unwrap();
    let andaime_store::EnrollOutcome::Enrolled { worker_id, .. } = outcome else { panic!("enrolled") };
    worker_id
}

impl Hub {
    /// Connects `worker_id` with `capabilities`, as a session would; what the hub sends it
    /// comes out of the receiver.
    pub(crate) fn attach(&self, worker_id: &str, capabilities: Capabilities) -> mpsc::Receiver<ControllerMsg> {
        let (tx, rx) = mpsc::channel(SESSION_QUEUE);
        let now = Instant::now();
        let conn = Conn {
            conn_id: self.next_conn.fetch_add(1, Ordering::Relaxed),
            tx: Some(tx),
            name: worker_id.to_owned(),
            address: "127.0.0.1:9".into(),
            connected: now,
            last_seen: now,
            silent: false,
            draining: false,
            capabilities,
            load: Load::default(),
        };
        self.conns().insert(worker_id.to_owned(), conn);
        self.emit(HubEvent::Workers);
        rx
    }

    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    /// Drops every connection as one that nothing came from for `secs`.
    pub(crate) fn hears_nothing(&self, secs: u64) {
        for c in self.conns().values_mut() {
            c.last_seen = Instant::now().checked_sub(Duration::from_secs(secs)).expect("the machine is up for longer");
        }
        self.reap(Duration::from_secs(secs.saturating_sub(1)));
        self.emit(HubEvent::Workers);
    }

    /// The answer of `worker_id` to a call, as its session would hand it on.
    pub(crate) async fn answered(&self, worker_id: &str, exec_id: &str, output: ToolOutput) {
        self.exec_done(worker_id, exec_id.to_owned(), output, 1).await;
    }
}
