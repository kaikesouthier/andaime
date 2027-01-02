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
        self.attach_with_load(worker_id, capabilities, Load::default())
    }

    /// A load with the disk comfortably full of room vs nearly full, for tests.
    pub(crate) fn disk(free_mb: u64) -> Load {
        Load {
            disk_free_mb: free_mb,
            disk_total_mb: 200 * 1024,
            disk_free_files: 5_000_000,
            disk_total_files: 10_000_000,
            ..Load::default()
        }
    }

    /// The same, with `load` as the worker's last heartbeat reported it.
    pub(crate) fn attach_with_load(
        &self,
        worker_id: &str,
        capabilities: Capabilities,
        load: Load,
    ) -> mpsc::Receiver<ControllerMsg> {
        let (tx, rx) = mpsc::channel(SESSION_QUEUE);
        let now = Instant::now();
        let conn = Conn {
            conn_id: self.next_conn.fetch_add(1, Ordering::Relaxed),
            tx: Some(tx),
            cancel: CancellationToken::new(),
            name: worker_id.to_owned(),
            address: "127.0.0.1:9".into(),
            connected: now,
            last_seen: now,
            silent: false,
            draining: false,
            capabilities,
            load,
            short_since: load.short_of_disk().then_some(now),
        };
        if let Some(old) = self.conns().insert(worker_id.to_owned(), conn) {
            old.cancel.cancel();
        }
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

    /// A heartbeat from the connected `worker_id` carrying `load`, as its session would record it.
    pub(crate) fn beat(&self, worker_id: &str, load: Load) {
        let conn_id = self.conns().get(worker_id).map(|c| c.conn_id);
        if let Some(conn_id) = conn_id {
            let _ = self.touch(worker_id, conn_id, Some(load));
        }
    }
}
