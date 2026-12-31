//! Updating this worker: receives the release the controller offers, hands it to the machine's
//! root, and says how it went (see `andaime_proto`'s module docs and [`andaime_release`]).
//!
//! The download is a connection and a task of its own, so heartbeats and calls go on beside it. It
//! outlives the session: a cut is retried, and what arrived is kept, also across a restart. The
//! controller offers the update again on every connection, with the same id, and gets the answer
//! from where the update is ([`Updates::offer`]).
//!
//! The owner's signature is checked here only to save the machine a useless download. Root checks
//! it again, on its own copy: nothing this process says or writes is believed.

mod download;

use andaime_proto::{BuildInfo, UpdateOutcome, UpdateStatus, WorkerMsg};
use andaime_release::apply::Paths;
use andaime_release::{Identity, Outcome, PublicKey, ReleaseError, Report, Staging, read_report};
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// How often root's result is looked for.
const RESULT_EVERY: Duration = Duration::from_secs(1);

/// The machine's side of updates. [`UpdateSetup::default`] is the installed worker's.
#[derive(Clone, Debug)]
pub struct UpdateSetup {
    pub paths: Paths,
    /// What this process runs.
    pub identity: Identity,
    /// systemd's id of this start: root tells by it which process reached the controller. `None`
    /// when systemd did not start this process; root then waits for no word from it.
    pub invocation: Option<String>,
}

impl Default for UpdateSetup {
    fn default() -> Self {
        let invocation = std::env::var("INVOCATION_ID").ok();
        Self { paths: Paths::default(), identity: Identity::own(), invocation }
    }
}

/// Updates of this worker process.
pub(crate) struct Updates {
    setup: UpdateSetup,
    staging: Staging,
    /// Root looks for a release in one folder. A worker that keeps its data elsewhere, such as one
    /// started by hand, cannot be updated.
    watched: bool,
    controller: String,
    out: mpsc::Sender<WorkerMsg>,
    /// How the last welcomed session connected.
    tls: Mutex<Option<Arc<rustls::ClientConfig>>>,
    job: Mutex<Option<Job>>,
}

/// The update under way, or the last one.
struct Job {
    request: String,
    /// The last thing said about it.
    said: Arc<Mutex<Option<UpdateStatus>>>,
    /// The controller gave it up.
    cancel: CancellationToken,
    /// This process stops, or another update takes its place.
    quit: CancellationToken,
    task: JoinHandle<()>,
}

/// Why an update ended before root had it.
enum End {
    /// Say nothing: the next offer goes on from here.
    Quit,
    Cancelled,
    Refused(String),
}

impl From<ReleaseError> for End {
    fn from(e: ReleaseError) -> Self {
        Self::Refused(e.to_string())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs file work off the async threads.
async fn off_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, End> {
    tokio::task::spawn_blocking(work).await.map_err(|_| End::Quit)
}

impl Updates {
    pub(crate) fn new(setup: UpdateSetup, data_dir: &Path, controller: &str, out: mpsc::Sender<WorkerMsg>) -> Self {
        Self {
            staging: Staging::new(&setup.paths.worker_data),
            watched: setup.paths.worker_data == data_dir,
            setup,
            controller: controller.to_owned(),
            out,
            tls: Mutex::new(None),
            job: Mutex::new(None),
        }
    }

    /// Whether this machine is set up to install what this worker stages. Root tells by systemd's
    /// invocation id which process reached the controller, so one started by hand could never
    /// prove itself and is not offered an update.
    fn possible(&self) -> bool {
        self.watched
            && self.setup.invocation.is_some()
            && self.setup.paths.public_key.exists()
            && self.setup.paths.updater.exists()
    }

    /// What the controller learns with every connection.
    pub(crate) fn build_info(&self) -> BuildInfo {
        let Identity { version, commit, build, target } = self.setup.identity.clone();
        BuildInfo { version, commit, build, target, updates: self.possible() }
    }

    /// The controller welcomed this process, connected with `tls`. After an update that is what
    /// root waits for: without this mark it puts the version before back.
    pub(crate) async fn welcomed(&self, tls: Arc<rustls::ClientConfig>) {
        *lock(&self.tls) = Some(tls);
        let Some(invocation) = self.setup.invocation.clone().filter(|_| self.possible()) else { return };
        let (staging, build) = (self.staging.clone(), self.setup.identity.build);
        if let Ok(Err(e)) = off_thread(move || staging.mark_healthy(build, &invocation)).await {
            tracing::warn!(error = %e, "could not note that the controller welcomed this version");
        }
    }

    /// Takes on the offered update. For the one this process already has, returns what to answer.
    pub(crate) fn offer(self: &Arc<Self>, request: String, manifest: String, signature: String) -> Option<WorkerMsg> {
        if !self.possible() {
            let reason = "this machine has no release key or no updater: update it by hand once".to_owned();
            return Some(WorkerMsg::Update { request, status: UpdateStatus::Refused { reason } });
        }
        let mut job = lock(&self.job);
        if let Some(job) = job.as_ref().filter(|job| job.request == request) {
            return lock(&job.said).clone().map(|status| WorkerMsg::Update { request, status });
        }
        tracing::info!(%request, "the controller offers an update");
        let before = job.take().map(|old| {
            old.quit.cancel();
            old.task
        });
        let (cancel, quit, said) = (CancellationToken::new(), CancellationToken::new(), Arc::default());
        let run = Run {
            updates: Arc::clone(self),
            request: request.clone(),
            said: Arc::clone(&said),
            cancel: cancel.clone(),
            quit: quit.clone(),
        };
        let task = tokio::spawn(async move {
            // Two of them would write into one file.
            if let Some(before) = before
                && let Err(e) = before.await
            {
                tracing::warn!(error = %e, "the update before ended badly");
            }
            run.update(&manifest, &signature).await;
        });
        *job = Some(Job { request, said, cancel, quit, task });
        None
    }

    /// The controller gave `request` up.
    pub(crate) fn cancel(&self, request: &str) {
        if let Some(job) = lock(&self.job).as_ref().filter(|job| job.request == request) {
            job.cancel.cancel();
        }
    }

    /// Ends what is under way. What was downloaded stays, for the next start.
    pub(crate) async fn stop(&self) {
        let job = lock(&self.job).take();
        if let Some(job) = job {
            job.quit.cancel();
            if let Err(e) = job.task.await {
                tracing::warn!(error = %e, "an update ended badly");
            }
        }
    }
}

/// One update, from the offer to root's result.
struct Run {
    updates: Arc<Updates>,
    request: String,
    said: Arc<Mutex<Option<UpdateStatus>>>,
    cancel: CancellationToken,
    quit: CancellationToken,
}

impl Run {
    async fn update(self, manifest: &str, signature: &str) {
        let staging = self.updates.staging.clone();
        let end = match self.receive(manifest, signature).await {
            Ok(()) => self.wait_for_root().await,
            Err(end) => end,
        };
        let status = match end {
            End::Quit => return,
            End::Cancelled => UpdateStatus::Cancelled,
            End::Refused(reason) => {
                tracing::warn!(request = %self.request, %reason, "not taking the update");
                UpdateStatus::Refused { reason }
            }
        };
        if let Ok(Err(e)) = off_thread(move || staging.clear()).await {
            tracing::warn!(error = %e, "could not remove the rest of an update");
        }
        self.say(status).await;
    }

    /// Tells the controller, which hears it again with its next offer should this get lost.
    async fn say(&self, status: UpdateStatus) {
        *lock(&self.said) = Some(status.clone());
        let msg = WorkerMsg::Update { request: self.request.clone(), status };
        tokio::select! {
            sent = self.updates.out.send(msg) => {
                if sent.is_err() {
                    tracing::debug!("the outbound queue is closed");
                }
            }
            () = self.quit.cancelled() => {}
        }
    }

    /// As [`Run::say`], for what is worth nothing a second later: dropped when it cannot go now.
    fn say_progress(&self, received: u64, total: u64) {
        let status = UpdateStatus::Downloading { received, total };
        *lock(&self.said) = Some(status.clone());
        let _ = self.updates.out.try_send(WorkerMsg::Update { request: self.request.clone(), status });
    }

    /// Waits for `work`, unless this update is given up meanwhile.
    async fn unless_given_up<T>(&self, work: impl Future<Output = T>) -> Result<T, End> {
        tokio::select! {
            biased;
            () = self.quit.cancelled() => Err(End::Quit),
            () = self.cancel.cancelled() => Err(End::Cancelled),
            out = work => Ok(out),
        }
    }

    async fn report(&self) -> Result<Option<Report>, End> {
        let state = self.updates.setup.paths.state.clone();
        match off_thread(move || read_report(&state)).await? {
            Ok(report) => Ok(report.filter(|r| r.request == self.request)),
            Err(e) => {
                tracing::warn!(error = %e, "could not read the last update's result");
                Ok(None)
            }
        }
    }

    /// Gets the release to where root takes it, unless root is done with it or at it already.
    async fn receive(&self, manifest: &str, signature: &str) -> Result<(), End> {
        let setup = &self.updates.setup;
        if self.report().await?.is_some() {
            return Ok(());
        }
        let (key, bytes, hex) = (setup.paths.public_key.clone(), manifest.to_owned(), signature.to_owned());
        let release = off_thread(move || PublicKey::load(&key)?.open(bytes.as_bytes(), &hex)).await??;
        let own = &setup.identity;
        if release.build == own.build {
            if release.version == own.version && release.commit == own.commit && release.target == own.target {
                // Root installed it and started this process, and is still watching it.
                return Ok(());
            }
            let reason = format!(
                "the release has this worker's build {} but says {} {} for {}; this worker is {} {} for {}",
                own.build, release.version, release.commit, release.target, own.version, own.commit, own.target,
            );
            return Err(End::Refused(reason));
        }
        if release.build < own.build {
            let reason =
                format!("the release is build {}, older than this worker's build {}", release.build, own.build);
            return Err(End::Refused(reason));
        }
        if release.target != own.target {
            let reason = format!("the release is for {}, and this worker runs {}", release.target, own.target);
            return Err(End::Refused(reason));
        }
        let staging = self.updates.staging.clone();
        let (bytes, hex) = (manifest.to_owned(), signature.to_owned());
        off_thread(move || staging.begin(bytes.as_bytes(), &hex)).await??;
        self.download(&release).await?;
        self.unless_given_up(std::future::ready(())).await?;
        let (staging, request) = (self.updates.staging.clone(), self.request.clone());
        off_thread(move || staging.commit(&request)).await??;
        tracing::info!(version = %release.version, build = release.build, "the update is ready for root to install");
        self.say(UpdateStatus::Staged).await;
        Ok(())
    }

    /// Root restarts this process on the way, so this ends only for an update that changed nothing,
    /// or in the process that runs after it.
    async fn wait_for_root(&self) -> End {
        let mut asked_to_stop = false;
        loop {
            match self.report().await {
                Ok(Some(Report { outcome, reason, .. })) => {
                    let outcome = match outcome {
                        Outcome::Installed => UpdateOutcome::Installed,
                        Outcome::Refused => UpdateOutcome::Refused,
                        Outcome::RolledBack => UpdateOutcome::RolledBack,
                        Outcome::Failed => UpdateOutcome::Failed,
                    };
                    tracing::info!(?outcome, %reason, "root is done with the update");
                    let staging = self.updates.staging.clone();
                    if let Ok(Err(e)) = off_thread(move || staging.clear()).await {
                        tracing::warn!(error = %e, "could not remove the rest of an update");
                    }
                    self.say(UpdateStatus::Ended { outcome, reason }).await;
                    return End::Quit;
                }
                Ok(None) => {}
                Err(end) => return end,
            }
            tokio::select! {
                () = tokio::time::sleep(RESULT_EVERY) => {}
                () = self.quit.cancelled() => return End::Quit,
                () = self.cancel.cancelled(), if !asked_to_stop => {
                    asked_to_stop = true;
                    let staging = self.updates.staging.clone();
                    if matches!(off_thread(move || staging.withdraw()).await, Ok(Ok(true))) {
                        return End::Cancelled;
                    }
                    // Too late: root has it.
                    self.say(UpdateStatus::Staged).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_release::{SecretKey, TARGET};
    use std::fs;
    use std::sync::Arc;

    fn updates(invocation: Option<&str>, identity: Identity, dir: &Path, key: &SecretKey) -> Updates {
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        let paths = Paths {
            binary: dir.join("bin/andaime"),
            updater: dir.join("lib/updater"),
            public_key: dir.join("release.pub"),
            worker_data: data.clone(),
            state: dir.join("state"),
        };
        fs::create_dir_all(paths.updater.parent().unwrap()).unwrap();
        fs::write(&paths.updater, "updater").unwrap();
        fs::write(&paths.public_key, key.public().to_string()).unwrap();
        let setup = UpdateSetup { paths, identity, invocation: invocation.map(str::to_owned) };
        let (out, _rx) = mpsc::channel(1);
        Updates::new(setup, &data, "ctl:7301", out)
    }

    fn own() -> Identity {
        Identity { version: "0.1.0".into(), commit: "abc".into(), build: 7, target: TARGET.into() }
    }

    #[test]
    fn a_worker_systemd_did_not_start_is_not_offered_updates() {
        let dir = tempfile::tempdir().unwrap();
        let key = SecretKey::create(&dir.path().join("release.key")).unwrap();
        assert!(!updates(None, own(), dir.path(), &key).build_info().updates);
        assert!(updates(Some("run1"), own(), dir.path(), &key).build_info().updates);
    }

    #[tokio::test]
    async fn an_offer_with_this_workers_build_and_another_identity_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let key = SecretKey::create(&dir.path().join("release.key")).unwrap();
        let updates = Arc::new(updates(Some("run1"), own(), dir.path(), &key));
        let receive = |version: &str, commit: &str, target: &str, build: u64| {
            let manifest = format!(
                r#"{{"format":1,"product":"andaime","version":"{version}","commit":"{commit}","build":{build},"target":"{target}","sha256":"{}","size":1}}"#,
                "ab".repeat(32),
            );
            let signature = key.sign(manifest.as_bytes());
            let updates = Arc::clone(&updates);
            async move {
                let run = Run {
                    updates,
                    request: "op-1".into(),
                    said: Arc::default(),
                    cancel: CancellationToken::new(),
                    quit: CancellationToken::new(),
                };
                run.receive(&manifest, &signature).await
            }
        };
        let own = own();
        // Root installed it and started this process: there is nothing to do.
        assert!(receive(&own.version, &own.commit, &own.target, own.build).await.is_ok());
        // Same build, another identity: it is no release this worker can wait for root on.
        let result = receive("0.2.0", &own.commit, &own.target, own.build).await;
        let Err(End::Refused(reason)) = result else { panic!("the offer was not refused") };
        assert!(reason.contains("this worker's build"), "{reason}");
        let result = receive(&own.version, "def", &own.target, own.build).await;
        assert!(matches!(result, Err(End::Refused(_))));
    }
}
