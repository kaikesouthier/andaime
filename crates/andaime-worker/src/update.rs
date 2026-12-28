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

use crate::{Address, WorkerError, connect};
use andaime_proto::{BuildInfo, RELEASE_PATH, UpdateOutcome, UpdateStatus, WorkerMsg};
use andaime_release::apply::Paths;
use andaime_release::{Identity, Manifest, Outcome, PublicKey, ReleaseError, Report, Staging, read_report};
use hyper::body::{Body as _, Bytes, Incoming};
use hyper::header::{CONTENT_RANGE, HOST, RANGE};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use std::future::{Future, poll_fn};
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::fs::File;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How long the controller may take to answer a request, and to send the next bytes.
const ANSWER_WITHIN: Duration = Duration::from_secs(30);
const NEXT_BYTES_WITHIN: Duration = Duration::from_secs(60);
/// Between two tries of a download: doubled each time, up to the longest.
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// Requests in a row the controller may turn down. More than one, since it refuses the old
/// certificate for a moment while this worker switches to a renewed one.
const MAX_TURNED_DOWN: u32 = 5;
/// Complete downloads that may turn out not to be the release: one may have been resumed onto
/// bytes a crash damaged.
const MAX_DAMAGED: u32 = 2;
/// How often the controller hears how far a download is.
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// How often root's result is looked for.
const RESULT_EVERY: Duration = Duration::from_secs(1);
/// How much of an error page is worth reading.
const MAX_REASON: usize = 512;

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

/// How one try of a download ended.
enum Try {
    Complete,
    /// The connection, not the release: try again.
    Cut(String),
    TurnedDown(String),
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

    /// Whether this machine is set up to install what this worker stages.
    fn possible(&self) -> bool {
        self.watched && self.setup.paths.public_key.exists() && self.setup.paths.updater.exists()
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
            // Root installed it and started this process, and is still watching it.
            return Ok(());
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

    /// Downloads the binary, over as many connections as it takes, and checks it.
    async fn download(&self, release: &Manifest) -> Result<(), End> {
        let mut pause = FIRST_PAUSE;
        let (mut turned_down, mut damaged) = (0, 0);
        loop {
            let started = Instant::now();
            match self.fetch(release).await? {
                Try::Complete => {
                    let (path, release) = (self.updates.staging.partial(), release.clone());
                    let Err(e) = off_thread(move || {
                        release.check_binary(&path).inspect_err(|_| {
                            // Nothing of it is worth resuming. If it stays, the next try says so.
                            let _ = std::fs::remove_file(&path);
                        })
                    })
                    .await?
                    else {
                        return Ok(());
                    };
                    damaged += 1;
                    if damaged >= MAX_DAMAGED {
                        return Err(e.into());
                    }
                    tracing::warn!(error = %e, "the downloaded release is damaged; starting over");
                }
                Try::Cut(why) => {
                    tracing::info!(%why, "the download of a release was cut; it goes on in a moment");
                    turned_down = 0;
                }
                Try::TurnedDown(why) => {
                    turned_down += 1;
                    if turned_down >= MAX_TURNED_DOWN {
                        return Err(End::Refused(format!("the controller did not hand out the release: {why}")));
                    }
                }
            }
            if started.elapsed() > LONGEST_PAUSE {
                pause = FIRST_PAUSE;
            }
            self.unless_given_up(tokio::time::sleep(pause + crate::jitter(pause / 2))).await?;
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }

    /// One connection's worth of the binary, appended to what is there.
    async fn fetch(&self, release: &Manifest) -> Result<Try, End> {
        let path = self.updates.staging.partial();
        let mut file = PartialFile::open(path, release.size).await?;
        if file.have == release.size {
            return Ok(Try::Complete);
        }
        let fetched = self.fetch_into(&mut file, release).await;
        // Also when it was given up: what is still on its way to the file would land in the next
        // download of it.
        file.finish().await?;
        fetched
    }

    async fn fetch_into(&self, file: &mut PartialFile, release: &Manifest) -> Result<Try, End> {
        let mut body = match self.unless_given_up(self.request(release, file.have)).await? {
            Ok(Answer::From(at, body)) => {
                if at != file.have {
                    // It ignored the range.
                    file.cut_to(at).await?;
                }
                body
            }
            Ok(Answer::No(why)) => return Ok(Try::TurnedDown(why)),
            Err(why) => return Ok(Try::Cut(why)),
        };
        self.say_progress(file.have, release.size);
        let mut told = Instant::now();
        while file.have < release.size {
            let next = tokio::time::timeout(NEXT_BYTES_WITHIN, next_bytes(&mut body.incoming));
            let bytes = match self.unless_given_up(next).await? {
                Ok(Some(Ok(bytes))) => bytes,
                Ok(Some(Err(e))) => return Ok(Try::Cut(e.to_string())),
                Ok(None) => return Ok(Try::Cut("the connection closed".into())),
                Err(_) => return Ok(Try::Cut("no bytes came for a while".into())),
            };
            if bytes.len() as u64 > release.size - file.have {
                return Err(End::Refused("the controller sent more than the release has".into()));
            }
            file.append(&bytes).await?;
            if told.elapsed() >= PROGRESS_EVERY {
                told = Instant::now();
                self.say_progress(file.have, release.size);
            }
        }
        Ok(Try::Complete)
    }

    /// Asks for the binary from byte `have` on. An error is one of the connection.
    async fn request(&self, release: &Manifest, have: u64) -> Result<Answer, String> {
        let tls = lock(&self.updates.tls).clone().ok_or("not connected yet")?;
        let controller = &self.updates.controller;
        let authority = Address::parse(controller).map_err(|e| e.to_string())?.authority();
        let request = Request::get(format!("{RELEASE_PATH}/{}", release.sha256))
            .header(HOST, authority)
            .header(RANGE, format!("bytes={have}-"))
            .body(String::new())
            .map_err(|e| e.to_string())?;
        let stream = connect(controller, tls).await.map_err(|e: WorkerError| e.to_string())?;
        let ask = async {
            let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
            let connection = Connection(tokio::spawn(async move {
                if let Err(e) = connection.await {
                    tracing::debug!(error = %e, "the connection of a download ended");
                }
            }));
            let answer = sender.send_request(request).await?;
            let status = answer.status();
            let from = answer.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).and_then(range_start);
            let mut body = Body { incoming: answer.into_body(), _connection: connection };
            Ok::<_, hyper::Error>(match (status, from) {
                (StatusCode::OK, _) => Ok(Answer::From(0, body)),
                (StatusCode::PARTIAL_CONTENT, Some(from)) if from == have => Ok(Answer::From(have, body)),
                _ if status.is_client_error() => {
                    let text = next_bytes(&mut body.incoming).await.and_then(Result::ok).unwrap_or_default();
                    let text = String::from_utf8_lossy(text.get(..MAX_REASON).unwrap_or(&text)).trim().to_owned();
                    Ok(Answer::No(if text.is_empty() { status.to_string() } else { text }))
                }
                _ => Err(format!("the controller answered {status}")),
            })
        };
        match tokio::time::timeout(ANSWER_WITHIN, ask).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("the controller did not answer in time".into()),
        }
    }
}

/// The controller's answer to a request for the binary.
enum Answer {
    /// The bytes from this one on.
    From(u64, Body),
    /// It does not want to, and says why.
    No(String),
}

struct Body {
    incoming: Incoming,
    _connection: Connection,
}

/// The task that moves a connection's bytes. It ends with this.
struct Connection(JoinHandle<()>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn next_bytes(body: &mut Incoming) -> Option<Result<Bytes, hyper::Error>> {
    loop {
        match poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await? {
            Ok(frame) => {
                // Anything else is trailers.
                if let Ok(bytes) = frame.into_data() {
                    return Some(Ok(bytes));
                }
            }
            Err(e) => return Some(Err(e)),
        }
    }
}

/// The first byte of `bytes 5-9/10`.
fn range_start(content_range: &str) -> Option<u64> {
    content_range.strip_prefix("bytes ")?.split_once('-')?.0.parse().ok()
}

/// The binary as far as it has arrived.
struct PartialFile {
    path: PathBuf,
    file: File,
    have: u64,
}

impl PartialFile {
    async fn open(path: PathBuf, size: u64) -> Result<Self, End> {
        let opened = async {
            let file = File::options().create(true).append(true).open(&path).await?;
            let have = file.metadata().await?.len();
            Ok((file, have))
        };
        match opened.await {
            Ok((file, have)) => {
                let mut partial = Self { path, file, have };
                if have > size {
                    partial.cut_to(0).await?;
                }
                Ok(partial)
            }
            Err(e) => Err(problem(&path, &e)),
        }
    }

    async fn append(&mut self, bytes: &[u8]) -> Result<(), End> {
        self.file.write_all(bytes).await.map_err(|e| problem(&self.path, &e))?;
        self.have += bytes.len() as u64;
        Ok(())
    }

    async fn cut_to(&mut self, len: u64) -> Result<(), End> {
        self.file.set_len(len).await.map_err(|e| problem(&self.path, &e))?;
        self.have = len;
        Ok(())
    }

    /// Waits until everything appended is in the file.
    async fn finish(&mut self) -> Result<(), End> {
        self.file.flush().await.map_err(|e| problem(&self.path, &e))
    }
}

/// This machine's disk is in the way, and trying again would not help.
fn problem(path: &Path, e: &io::Error) -> End {
    End::Refused(format!("the release could not be saved: {}: {e}", path.display()))
}
