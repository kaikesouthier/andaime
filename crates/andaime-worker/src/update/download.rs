//! The download of a release: over as many connections as it takes, onto what had arrived before.

use super::{End, Run, lock, off_thread};
use crate::{Address, WorkerError, connect};
use andaime_proto::RELEASE_PATH;
use andaime_release::Manifest;
use hyper::body::{Body as _, Bytes, Incoming};
use hyper::header::{CONTENT_RANGE, HOST, RANGE};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use std::future::poll_fn;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::AsyncWriteExt as _;
use tokio::task::JoinHandle;
use tokio::time::Instant;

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

/// How much of an error page is worth reading.
const MAX_REASON: usize = 512;

/// How one try of a download ended.
enum Try {
    Complete,
    /// The connection, not the release: try again.
    Cut(String),
    TurnedDown(String),
}

impl Run {
    /// Downloads the binary, over as many connections as it takes, and checks it.
    pub(super) async fn download(&self, release: &Manifest) -> Result<(), End> {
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
