//! Places: parts of a service that only one call may use at a time, such as a range of ids for
//! virtual machines and the addresses they get.
//!
//! A call asks for one and keeps it until it ends or gives it back. Then the `release` program
//! tidies it up, and only after that ended well is it free again. Who holds what is written to
//! the store before the caller hears of it, so a restart of the controller forgets no place.

use super::forward::Refusal;
use super::key::Key;
use super::settings::{KeySource, Release, Service, share};
use super::{Ready, Services};
use crate::hub::{Hub, HubEvent};
use andaime_store::{ExecRow, Level, NewEvent, Store, StoreError, now_ms};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Where the store's `meta` keeps who holds the places of a service.
const META: &str = "services.places.";
/// The folder in the data dir for header files of keys that come from the environment.
const HEADER_DIR: &str = "services";
/// After this many failed releases in a row the owner hears of it, once.
const TELL_AFTER: u32 = 3;
/// How much of what a release program prints last is kept for the log and the owner.
const TAIL: usize = 2000;

type Values = BTreeMap<String, String>;

/// A place that is not free.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Taken {
    /// Its number in the configuration when it was given out.
    place: usize,
    /// What it has. Kept here too: it is tidied up as what it was, also when the configuration
    /// has changed since.
    values: Values,
    /// The call that holds it, or held it.
    exec: String,
    since: i64,
    /// Set once the call is done with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    releasing: Option<Releasing>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Releasing {
    /// How often it failed.
    tries: u32,
    /// Not before this time.
    next_at: i64,
    /// The owner knows that it keeps failing.
    told: bool,
}

/// What the store keeps of a service's places.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Ledger {
    taken: Vec<Taken>,
    /// Calls that are still open but lost their place, because their worker was away for too
    /// long. Should one come back, it must not go on with what may be another's by now.
    lost: Vec<String>,
}

#[derive(Default)]
struct State {
    ledger: Ledger,
    /// The numbers of the places whose release program runs now.
    running: HashSet<usize>,
}

/// The places of one service.
pub(super) struct Places {
    service: String,
    state: Mutex<State>,
    /// A place became free.
    free: Notify,
    /// How many are not free, for the owner's view.
    taken: AtomicUsize,
}

impl Places {
    pub(super) async fn load(store: &Store, service: &Service) -> Result<Self, StoreError> {
        let stored = store.meta(&format!("{META}{}", service.name)).await?;
        let ledger: Ledger = match stored.map(|text| serde_json::from_str(&text)).transpose() {
            Ok(ledger) => ledger.unwrap_or_default(),
            Err(e) => {
                // Not overwritten until a place is taken: the owner may still read it.
                let service = &service.name;
                tracing::error!(%service, error = %e, "who holds a service's places is unreadable; all count as free");
                Ledger::default()
            }
        };
        let taken = AtomicUsize::new(ledger.taken.len());
        let state = Mutex::new(State { ledger, running: HashSet::new() });
        Ok(Self { service: service.name.clone(), state, free: Notify::new(), taken })
    }

    /// How many are not free.
    pub(super) fn taken(&self) -> usize {
        self.taken.load(Ordering::Relaxed)
    }

    /// Whether the open call `exec_id` lost the place it had.
    pub(super) async fn lost(&self, exec_id: &str) -> bool {
        self.state.lock().await.ledger.lost.iter().any(|l| l == exec_id)
    }

    /// Makes `next` the ledger, once the store has it.
    async fn write(&self, store: &Store, state: &mut State, next: Ledger) -> Result<(), StoreError> {
        let text = serde_json::to_string(&next).unwrap_or_default();
        store.set_meta(&format!("{META}{}", self.service), &text).await?;
        self.taken.store(next.taken.len(), Ordering::Relaxed);
        state.ledger = next;
        Ok(())
    }

    /// The place of `call`: the one it holds, or a free one, waited for if there is none now.
    pub(super) async fn take(&self, services: &Services, service: &Service, call: &ExecRow) -> Result<Value, Refusal> {
        let deadline = Instant::now() + services.times.place;
        loop {
            // Listening before looking, so one that becomes free in between is not missed.
            let free = self.free.notified();
            tokio::pin!(free);
            free.as_mut().enable();
            if let Some(place) = self.try_take(&services.store, service, &call.id).await? {
                return Ok(place);
            }
            if tokio::time::timeout_at(deadline, free).await.is_err() {
                let text = format!(
                    "all {} places of `{}` are in use; ask again, or do something else first",
                    service.places.len(),
                    service.name
                );
                return Err(Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "no_free_place", text).retry_after(10));
            }
        }
    }

    async fn try_take(&self, store: &Store, service: &Service, exec_id: &str) -> Result<Option<Value>, Refusal> {
        let failed = |e: StoreError| {
            tracing::warn!(service = %self.service, error = %e, "could not give out a place");
            Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "try_again", "the places could not be read").retry_after(5)
        };
        let mut state = self.state.lock().await;
        if let Some(mine) = state.ledger.taken.iter().find(|t| t.exec == exec_id && t.releasing.is_none()) {
            return Ok(Some(shown(mine)));
        }
        // It may have waited long: a call that ended meanwhile gets none.
        if !store.exec(exec_id).await.map_err(failed)?.is_some_and(|row| row.is_open()) {
            return Err(Refusal::new(StatusCode::FORBIDDEN, "call_ended", "the call has ended"));
        }
        let taken = &state.ledger.taken;
        let free = service.places.iter().enumerate().find(|(_, p)| !taken.iter().any(|t| share(&t.values, p)));
        let Some((at, values)) = free else { return Ok(None) };
        let new =
            Taken { place: at + 1, values: values.clone(), exec: exec_id.to_owned(), since: now_ms(), releasing: None };
        let place = shown(&new);
        let mut next = state.ledger.clone();
        next.taken.push(new);
        self.write(store, &mut state, next).await.map_err(failed)?;
        tracing::info!(service = %self.service, place = at + 1, exec = %exec_id, "a place was given out");
        Ok(Some(place))
    }

    /// Takes back the place `exec_id` holds. Returns whether it held one.
    pub(super) async fn give_back(&self, store: &Store, exec_id: &str) -> Result<bool, Refusal> {
        let mut state = self.state.lock().await;
        let mut next = state.ledger.clone();
        let Some(mine) = next.taken.iter_mut().find(|t| t.exec == exec_id && t.releasing.is_none()) else {
            return Ok(false);
        };
        mine.releasing = Some(Releasing::default());
        self.write(store, &mut state, next).await.map_err(|e| {
            tracing::warn!(service = %self.service, error = %e, "could not take back a place");
            let text = "the place could not be taken back now; it is when the call ends";
            Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "try_again", text).retry_after(5)
        })?;
        Ok(true)
    }
}

/// Read together with the place: agents made a machine in one command and looked for it in the next.
pub(super) const UNTIL: &str = "this command ends: then all that is in the place is removed. Make it, use it and \
                                check it in this one command, best in a script.";

/// A place as its caller gets it.
fn shown(taken: &Taken) -> Value {
    let mut place = json!({"place": taken.place, "until": UNTIL});
    if let Some(place) = place.as_object_mut() {
        place.extend(taken.values.iter().map(|(k, v)| (k.clone(), Value::from(v.as_str()))));
    }
    place
}

/// A release that ended.
struct Ended {
    service: String,
    taken: Taken,
    result: Result<(), String>,
}

impl Services {
    /// Takes back the places of calls that ended and tidies them up, and stores the counts, until
    /// `stop`. A release that runs then is stopped; the next start runs it again.
    pub(crate) async fn tend(self: Arc<Self>, hub: Arc<Hub>, stop: CancellationToken) {
        let mut events = hub.subscribe();
        let mut look = tokio::time::interval(self.times.look);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut away: HashMap<String, Instant> = HashMap::new();
        let mut releases: JoinSet<Ended> = JoinSet::new();
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                _ = look.tick() => self.counts.save(&self.store).await,
                event = events.recv() => match event {
                    // Fell behind: one of those missed may have been the end of a call.
                    Ok(HubEvent::ExecDone { .. }) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                () = self.flights.ended.notified() => {}
                Some(ended) = releases.join_next() => match ended {
                    Ok(ended) => self.released(&hub, ended).await,
                    Err(e) => tracing::error!(error = %e, "a release of a place broke off"),
                },
            }
            away.retain(|worker, _| !hub.is_connected(worker));
            for ready in self.ready.values() {
                if let Err(e) = self.look_after(ready, &hub, &mut away, &mut releases).await {
                    let service = &ready.service.name;
                    tracing::warn!(%service, error = %e, "could not look after a service's places");
                }
            }
        }
        releases.shutdown().await;
        self.counts.save(&self.store).await;
    }

    /// Notes which calls are done with their places, and starts the releases that are due.
    async fn look_after(
        self: &Arc<Self>,
        ready: &Ready,
        hub: &Hub,
        away: &mut HashMap<String, Instant>,
        releases: &mut JoinSet<Ended>,
    ) -> Result<(), StoreError> {
        let places = &ready.places;
        let mut state = places.state.lock().await;
        if state.ledger.taken.is_empty() && state.ledger.lost.is_empty() {
            return Ok(());
        }
        let mut next = state.ledger.clone();
        for taken in next.taken.iter_mut().filter(|t| t.releasing.is_none()) {
            let call = self.store.exec(&taken.exec).await?.filter(ExecRow::is_open);
            let done = match &call {
                None => true,
                Some(call) => self.gone(hub, away, &call.worker_id),
            };
            if done {
                let (service, place) = (&places.service, taken.place);
                tracing::info!(%service, place, exec = %taken.exec, "a call is done with its place");
                taken.releasing = Some(Releasing::default());
                if call.is_some() {
                    next.lost.push(taken.exec.clone());
                }
            }
        }
        let mut lost = Vec::with_capacity(next.lost.len());
        for exec_id in std::mem::take(&mut next.lost) {
            if self.store.exec(&exec_id).await?.is_some_and(|row| row.is_open()) {
                lost.push(exec_id);
            }
        }
        next.lost = lost;
        let Some(release) = &ready.service.release else {
            // Nothing to tidy up: free as soon as nothing of the call is on its way any more.
            next.taken.retain(|t| t.releasing.is_none() || self.flights.any(&t.exec));
            let freed = next.taken.len() < state.ledger.taken.len();
            if next.taken != state.ledger.taken || next.lost != state.ledger.lost {
                places.write(&self.store, &mut state, next).await?;
            }
            if freed {
                places.free.notify_waiters();
            }
            return Ok(());
        };
        if next.taken != state.ledger.taken || next.lost != state.ledger.lost {
            places.write(&self.store, &mut state, next).await?;
        }
        let now = now_ms();
        for taken in state.ledger.taken.clone() {
            let due = taken.releasing.as_ref().is_some_and(|r| r.next_at <= now) && !self.flights.any(&taken.exec);
            if !due || !state.running.insert(taken.place) {
                continue;
            }
            let (services, release) = (Arc::clone(self), release.clone());
            let service = ready.service.name.clone();
            releases.spawn(async move {
                let result = services.release(&service, &release, &taken).await;
                Ended { service, taken, result }
            });
        }
        Ok(())
    }

    /// Whether `worker` has been away for so long that its calls' places are taken back.
    fn gone(&self, hub: &Hub, away: &mut HashMap<String, Instant>, worker: &str) -> bool {
        !hub.is_connected(worker)
            && away.entry(worker.to_owned()).or_insert_with(Instant::now).elapsed() >= self.times.away
    }

    /// Runs the program that tidies up a place.
    async fn release(&self, service: &str, release: &Release, taken: &Taken) -> Result<(), String> {
        let ready = self.ready.get(service).ok_or("the service is gone")?;
        let key = ready.service.key.read(&self.env).await?;
        let (file, _made) = match &ready.service.key {
            KeySource::File(path) => (path.clone(), None),
            KeySource::Env { .. } => {
                let made = HeaderFile::write(&self.data_dir, service, taken.place, &key)?;
                (made.0.clone(), Some(made))
            }
        };
        tracing::info!(%service, place = taken.place, program = %release.command.display(), "tidying up a place");
        let mut command = tokio::process::Command::new(andaime_tools::program(&release.command));
        // Its own environment: the controller's holds keys it has no use for.
        command.env_clear();
        for name in ["PATH", "LANG", "TMPDIR", "SystemRoot", "ComSpec", "TEMP"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .env("PLACE", taken.place.to_string())
            .envs(taken.values.iter().map(|(name, value)| (format!("PLACE_{}", name.to_ascii_uppercase()), value)))
            .env("SERVICE_NAME", service)
            .env("SERVICE_URL", ready.service.url.as_str().trim_end_matches('/'))
            .env("SERVICE_HEADER_FILE", &file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(sha256) = &ready.service.cert_sha256 {
            command.env("SERVICE_CERT_SHA256", sha256);
        }
        let mut child = command.spawn().map_err(|e| format!("{} did not start: {e}", release.command.display()))?;
        let printed = tokio::spawn(tail(child.stdout.take(), child.stderr.take()));
        let ended = tokio::time::timeout(release.timeout, child.wait()).await;
        if ended.is_err() {
            // It is asked nothing: a program that hangs may not listen.
            let _ = child.kill().await;
        }
        // A process it left behind may hold its output open: that is not waited for.
        let printed = tokio::time::timeout(Duration::from_secs(2), printed).await;
        let printed = printed.ok().and_then(Result::ok).unwrap_or_default();
        let printed = key.mask.text(printed.trim());
        let with = |text: String| if printed.is_empty() { text } else { format!("{text}: {printed}") };
        match ended {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(with(format!("it ended with {status}"))),
            Ok(Err(e)) => Err(format!("it could not be waited for: {e}")),
            Err(_) => Err(with(format!("it took longer than {} s", release.timeout.as_secs()))),
        }
    }

    /// Frees a place whose release ended well, or plans the next try.
    async fn released(&self, hub: &Hub, ended: Ended) {
        let Ended { service, taken, result } = ended;
        let Some(ready) = self.ready.get(&service) else { return };
        let places = &ready.places;
        let mut state = places.state.lock().await;
        state.running.remove(&taken.place);
        let mut next = state.ledger.clone();
        let Some(at) = next.taken.iter().position(|t| t.exec == taken.exec && t.values == taken.values) else { return };
        let mut tell = None;
        match result {
            Ok(()) => {
                next.taken.remove(at);
                tracing::info!(%service, place = taken.place, "a place is free again");
            }
            Err(problem) => {
                let releasing = next.taken.get_mut(at).map(|t| t.releasing.get_or_insert_default());
                let Some(releasing) = releasing else { return };
                releasing.tries = releasing.tries.saturating_add(1);
                let (first, longest) = self.times.retry;
                let pause = first.saturating_mul(1 << releasing.tries.saturating_sub(1).min(16)).min(longest);
                releasing.next_at = now_ms().saturating_add(i64::try_from(pause.as_millis()).unwrap_or(i64::MAX));
                tracing::warn!(
                    %service, place = taken.place, tries = releasing.tries, again_in = ?pause, %problem,
                    "a place could not be tidied up"
                );
                if releasing.tries >= TELL_AFTER && !releasing.told {
                    releasing.told = true;
                    tell = Some(problem);
                }
            }
        }
        // A ledger the store did not take is not kept either: the place stays taken, and its
        // program, which must bear being run twice, runs again.
        if let Err(e) = places.write(&self.store, &mut state, next).await {
            tracing::warn!(%service, error = %e, "could not store what became of a place");
            return;
        }
        drop(state);
        places.free.notify_waiters();
        if let Some(problem) = tell {
            hub.note(NewEvent {
                level: Level::Warn,
                kind: "service",
                subject: service.clone(),
                title: format!("Place {} of {service} cannot be tidied up", taken.place),
                detail: format!(
                    "Its release program failed {TELL_AFTER} times: {problem}. It is tried again until it works; the \
                     place is not given out before."
                ),
                link: "",
            })
            .await;
        }
    }

    /// Removes header files a controller that was killed left behind.
    pub(super) async fn clear_header_files(&self) {
        let dir = self.data_dir.join(HEADER_DIR);
        if let Err(e) = tokio::fs::remove_dir_all(&dir).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(dir = %dir.display(), error = %e, "could not remove old header files");
        }
    }
}

/// The key as a file for the release program, for as long as that runs.
struct HeaderFile(PathBuf);

impl HeaderFile {
    fn write(data_dir: &Path, service: &str, place: usize, key: &Key) -> Result<Self, String> {
        let dir = data_dir.join(HEADER_DIR);
        andaime_pki::create_private_dir(&dir).map_err(|e| e.to_string())?;
        let file = Self(dir.join(format!("{service}-{place}.header")));
        let mut line = format!("{}: ", key.name).into_bytes();
        line.extend_from_slice(key.value.as_bytes());
        line.push(b'\n');
        andaime_pki::write_private(&file.0, &line).map_err(|e| e.to_string())?;
        Ok(file)
    }
}

impl Drop for HeaderFile {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0) {
            tracing::warn!(file = %self.0.display(), error = %e, "could not remove a header file");
        }
    }
}

/// The last of what a program prints on both outputs, however much it is.
async fn tail(stdout: Option<impl AsyncRead + Unpin>, stderr: Option<impl AsyncRead + Unpin>) -> String {
    async fn last(pipe: Option<impl AsyncRead + Unpin>) -> String {
        let Some(mut pipe) = pipe else { return String::new() };
        let mut kept: VecDeque<u8> = VecDeque::with_capacity(TAIL);
        let mut buf = [0; 1024];
        while let Ok(n @ 1..) = pipe.read(&mut buf).await {
            kept.extend(buf.iter().take(n));
            kept.drain(..kept.len().saturating_sub(TAIL));
        }
        String::from_utf8_lossy(kept.make_contiguous()).trim().to_owned()
    }
    let (out, err) = tokio::join!(last(stdout), last(stderr));
    if out.is_empty() || err.is_empty() { out + &err } else { format!("{err}\n{out}") }
}
