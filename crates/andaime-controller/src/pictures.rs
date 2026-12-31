//! The pictures tools made: files in the data dir, named by what is in them.
//!
//! A worker's result carries its pictures as bytes. The hub keeps them here before it stores the
//! result ([`keep`]), so the database and the agents' journals hold only names. The bytes are
//! read back when they are needed: for a model, just before the request goes out
//! ([`ShowPictures`]), and for the panel (`GET /api/pictures/{file}`).
//!
//! Pictures are for looking at while the work goes on, not an archive: they are swept after
//! [`KEEP_DAYS`], and earlier when they fill [`KEEP_BYTES`]. Whoever asks for one that is gone
//! gets its line of text.

use andaime_core::{ChatMessage, ChatRequest, ContentPart, MAX_PICTURE_BYTES, MAX_PICTURES, Picture, ToolOutput};
use andaime_provider::{EventStream, Provider, ProviderError, ProviderLoad};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha2::{Digest as _, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use std::{fs, io};
use tokio_util::sync::CancellationToken;

/// The folder in the data dir.
const FOLDER: &str = "pictures";
/// How long a picture is kept after a tool last made it.
pub const KEEP_DAYS: u64 = 7;
/// The most all pictures together may take; the oldest go first.
pub const KEEP_BYTES: u64 = 2 << 30;
/// Characters of a label that are kept.
const LABEL_CHARS: usize = 200;

/// The kinds of picture that are kept: the extension of the file and the media type.
const KINDS: [(&str, &str); 3] = [("jpg", "image/jpeg"), ("png", "image/png"), ("webp", "image/webp")];

/// The kept pictures.
#[derive(Clone, Debug)]
pub struct Pictures {
    folder: PathBuf,
    /// One picture is written at a time: two results can hold the same one.
    writing: Arc<Mutex<()>>,
}

/// A picture as it is sent to a browser.
#[derive(Debug)]
pub struct Kept {
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

impl Pictures {
    /// The pictures of the controller whose data dir is `data_dir`. Nothing is made until there is
    /// one to keep.
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self { folder: data_dir.join(FOLDER), writing: Arc::default() }
    }

    /// Reads a picture. `None` when `file` is not the name of a picture, or it is no longer kept.
    pub async fn read(&self, file: &str) -> Option<Kept> {
        let mime = media_type(file)?;
        match tokio::fs::read(self.folder.join(file)).await {
            Ok(bytes) => Some(Kept { mime, bytes }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                tracing::warn!(%file, error = %e, "could not read a picture");
                None
            }
        }
    }

    /// Removes what is too old, then the oldest until the rest fits.
    pub async fn sweep(&self) {
        let folder = self.folder.clone();
        let swept = tokio::task::spawn_blocking(move || {
            sweep(&folder, SystemTime::now(), Duration::from_secs(KEEP_DAYS * 86_400), KEEP_BYTES)
        });
        match swept.await {
            Ok(Ok(0)) | Err(_) => {}
            Ok(Ok(removed)) => tracing::debug!(removed, "swept old pictures"),
            Ok(Err(e)) => tracing::warn!(error = %e, "could not sweep old pictures"),
        }
    }

    /// Checks one picture of a result and writes its file. The error says why it is not one.
    fn store(&self, picture: Picture) -> Result<Picture, String> {
        let bytes = BASE64.decode(picture.data_base64.as_bytes()).map_err(|_| "its bytes are not base64".to_owned())?;
        if bytes.len() > MAX_PICTURE_BYTES {
            return Err(format!("it has {} KB, and {} are the most", bytes.len() >> 10, MAX_PICTURE_BYTES >> 10));
        }
        let Some((extension, mime)) = kind_of(&bytes) else {
            return Err("it is not a JPEG, PNG or WebP picture".to_owned());
        };
        if picture.mime != mime {
            return Err(format!("it says it is {}, but it is {mime}", picture.mime));
        }
        let file = format!("{}.{extension}", hex::encode(Sha256::digest(&bytes)));
        self.write(&file, &bytes).map_err(|e| {
            tracing::error!(%file, error = %e, "could not keep a picture");
            "the controller could not store it".to_owned()
        })?;
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        Ok(Picture {
            label: picture.label,
            mime: mime.to_owned(),
            data_base64: String::new(),
            file: Some(file),
            bytes: size,
        })
    }

    fn write(&self, file: &str, bytes: &[u8]) -> Result<(), String> {
        let path = self.folder.join(file);
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        // The same picture again, as a page that did not change makes it: it is new once more.
        if let Ok(old) = fs::OpenOptions::new().write(true).open(&path) {
            return old.set_modified(SystemTime::now()).map_err(|e| e.to_string());
        }
        andaime_pki::write_private(&path, bytes).map_err(|e| e.to_string())
    }
}

/// `output` with its pictures kept in files. One that cannot be is dropped, and the text says so.
pub(crate) async fn keep(pictures: Option<&Pictures>, mut output: ToolOutput) -> ToolOutput {
    if output.images.is_empty() {
        return output;
    }
    let images = std::mem::take(&mut output.images);
    let pictures = pictures.cloned();
    let kept = tokio::task::spawn_blocking(move || {
        let store = |picture: Picture| match &pictures {
            Some(pictures) => pictures.store(picture),
            None => Err("this controller keeps no pictures".to_owned()),
        };
        let one = |(n, picture): (usize, Picture)| {
            let label = one_line(&picture.label);
            let done = if n < MAX_PICTURES {
                store(Picture { label: label.clone(), ..picture })
            } else {
                Err(format!("a result has at most {MAX_PICTURES} pictures"))
            };
            done.map_err(|why| (label, why))
        };
        images.into_iter().enumerate().map(one).collect::<Vec<_>>()
    });
    for picture in kept.await.unwrap_or_default() {
        match picture {
            Ok(picture) => output.images.push(picture),
            Err((label, why)) => {
                let _ = write!(output.content, "\n[a picture is left out: {label}: {why}]");
            }
        }
    }
    output
}

/// A label as one short line: it comes from a worker, and stands between other lines.
fn one_line(label: &str) -> String {
    label.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(LABEL_CHARS).collect()
}

/// What the first bytes say a file is: its extension and media type.
fn kind_of(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    let [jpg, png, webp] = KINDS;
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(jpg)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(png)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some(webp)
    } else {
        None
    }
}

/// The media type of the picture `file` names; `None` for any other name, so that a name never
/// leads out of the folder.
fn media_type(file: &str) -> Option<&'static str> {
    let (hash, extension) = file.split_once('.')?;
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if hash.len() != 64 || !hash.bytes().all(hex) {
        return None;
    }
    KINDS.iter().find(|(e, _)| *e == extension).map(|(_, mime)| *mime)
}

/// Removes the files of `folder` older than `keep`, then the oldest until `most` bytes are left.
/// Returns how many went. A write that broke off leaves its temporary file, which ages as well.
fn sweep(folder: &Path, now: SystemTime, keep: Duration, most: u64) -> io::Result<usize> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() {
            files.push((meta.modified()?, meta.len(), entry.path()));
        }
    }
    files.sort_by_key(|(made, ..)| std::cmp::Reverse(*made));
    let (mut total, mut removed) = (0u64, 0);
    for (made, bytes, path) in files {
        total = total.saturating_add(bytes);
        let old = now.duration_since(made).is_ok_and(|age| age > keep);
        if old || total > most {
            fs::remove_file(path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// A provider whose requests get their pictures' bytes just before they go out. It stands behind
/// the limiter, so a request that waits for its turn holds names, not megabytes.
pub(crate) struct ShowPictures {
    inner: Arc<dyn Provider>,
    pictures: Pictures,
}

impl ShowPictures {
    pub(crate) fn new(inner: Arc<dyn Provider>, pictures: Pictures) -> Self {
        Self { inner, pictures }
    }

    /// Reads back the bytes of the request's pictures. One that is gone stays without, and is
    /// sent as its line.
    async fn load(&self, req: &mut ChatRequest) {
        for message in &mut req.messages {
            let ChatMessage::User { content } = message else { continue };
            for part in content {
                if let ContentPart::Picture(picture) = part
                    && !picture.has_data()
                    && let Some(file) = &picture.file
                    && let Some(kept) = self.pictures.read(file).await
                {
                    picture.data_base64 = BASE64.encode(&kept.bytes);
                }
            }
        }
    }
}

#[async_trait]
impl Provider for ShowPictures {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn load(&self) -> ProviderLoad {
        self.inner.load()
    }

    fn pace(&self, model: &str) -> Option<Duration> {
        self.inner.pace(model)
    }

    fn sends_reasoning(&self) -> bool {
        self.inner.sends_reasoning()
    }

    fn stream_capacity(&self) -> Option<u32> {
        self.inner.stream_capacity()
    }

    async fn stream(&self, mut req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.load(&mut req).await;
        self.inner.stream(req, cancel).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";
    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];

    fn picture(label: &str, mime: &str, bytes: &[u8]) -> Picture {
        Picture::new(label, mime, BASE64.encode(bytes))
    }

    fn files(dir: &Path) -> Vec<String> {
        let Ok(entries) = fs::read_dir(dir.join(FOLDER)) else { return Vec::new() };
        let mut names: Vec<String> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_results_pictures_become_files_and_only_their_names_stay() {
        let dir = tempfile::tempdir().unwrap();
        let pictures = Pictures::new(dir.path());
        let webp = [b"RIFF".as_slice(), &[1, 0, 0, 0], b"WEBPVP8 "].concat();
        let out = ToolOutput::ok("three views").with_images(vec![
            picture("/ at\n 375 px", "image/jpeg", JPEG),
            picture("/ at 1440 px", "image/png", PNG),
            picture("chart", "image/webp", &webp),
            picture("the first again", "image/jpeg", JPEG),
        ]);
        let kept = keep(Some(&pictures), out).await;
        assert_eq!(kept.content, "three views");
        assert_eq!(kept.images[0].label, "/ at 375 px", "one line");
        assert!(kept.images.iter().all(|p| !p.has_data()));
        assert_eq!(kept.images[0].bytes, 7);
        assert_eq!(kept.images[0].file, kept.images[3].file, "the same picture is one file");
        assert_eq!(files(dir.path()).len(), 3);
        let file = kept.images[1].file.clone().unwrap();
        assert_eq!(file, format!("{}.png", hex::encode(Sha256::digest(PNG))));
        let read = pictures.read(&file).await.unwrap();
        assert_eq!((read.mime, read.bytes.as_slice()), ("image/png", PNG));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir.path().join(FOLDER)), 0o700);
            assert_eq!(mode(&dir.path().join(FOLDER).join(&file)), 0o600);
        }
    }

    #[tokio::test]
    async fn what_is_no_picture_is_left_out_and_the_text_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let pictures = Pictures::new(dir.path());
        let mut big = JPEG.to_vec();
        big.resize(MAX_PICTURE_BYTES + 1, 0);
        let out = ToolOutput::ok("seen").with_images(vec![
            picture("page", "image/svg+xml", b"<svg onload=alert(1)>"),
            picture("lie", "image/jpeg", PNG),
            Picture::new("odd", "image/png", "not base64!"),
            picture("big", "image/jpeg", &big),
        ]);
        let kept = keep(Some(&pictures), out).await;
        assert!(kept.images.is_empty() && files(dir.path()).is_empty());
        for line in [
            "[a picture is left out: page: it is not a JPEG, PNG or WebP picture]",
            "[a picture is left out: lie: it says it is image/jpeg, but it is image/png]",
            "[a picture is left out: odd: its bytes are not base64]",
            "[a picture is left out: big: it has 1024 KB, and 1024 are the most]",
        ] {
            assert!(kept.content.contains(line), "{line}: {}", kept.content);
        }

        let many = (0..10u8).map(|n| picture(&format!("p{n}"), "image/jpeg", &[JPEG, &[n]].concat())).collect();
        let kept = keep(Some(&pictures), ToolOutput::ok("").with_images(many)).await;
        assert_eq!(kept.images.len(), MAX_PICTURES);
        assert_eq!(kept.content.matches("at most 8 pictures").count(), 2);

        let kept = keep(None, ToolOutput::ok("x").with_images(vec![picture("p", "image/jpeg", JPEG)])).await;
        assert!(kept.images.is_empty() && kept.content.contains("keeps no pictures"));
    }

    #[tokio::test]
    async fn only_the_name_of_a_picture_reads_one() {
        let dir = tempfile::tempdir().unwrap();
        let pictures = Pictures::new(dir.path());
        fs::create_dir(dir.path().join(FOLDER)).unwrap();
        fs::write(dir.path().join("owner.token"), "secret").unwrap();
        let hash = "a".repeat(64);
        fs::write(dir.path().join(FOLDER).join(format!("{hash}.html")), "<script>").unwrap();
        for name in [
            "../owner.token",
            "..%2Fowner.token",
            "owner.token",
            "",
            ".png",
            &format!("{hash}.html"),
            &format!("{hash}.PNG"),
            &format!("{hash}.png.exe"),
            &format!("{}.png", "A".repeat(64)),
            &format!("{}.png", "a".repeat(63)),
            &format!("{hash}.png/../../owner.token"),
        ] {
            assert!(media_type(name).is_none(), "{name}");
            assert!(pictures.read(name).await.is_none(), "{name}");
        }
        assert_eq!(media_type(&format!("{hash}.webp")), Some("image/webp"));
        assert!(pictures.read(&format!("{hash}.webp")).await.is_none(), "a name alone is no picture");
    }

    #[test]
    fn the_sweep_takes_the_old_and_then_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(FOLDER);
        let day = Duration::from_secs(86_400);
        assert_eq!(sweep(&folder, SystemTime::now(), day, 10).unwrap(), 0, "no folder yet");
        fs::create_dir(&folder).unwrap();
        let now = SystemTime::now();
        for (name, days, bytes) in [("a", 9, 1), ("b", 5, 40), ("c", 3, 40), ("d", 1, 40), ("e.tmp", 8, 1)] {
            let path = folder.join(name);
            fs::write(&path, vec![0; bytes]).unwrap();
            fs::OpenOptions::new().write(true).open(&path).unwrap().set_modified(now - day * days).unwrap();
        }
        assert_eq!(sweep(&folder, now, day * 7, 1000).unwrap(), 2);
        assert_eq!(files(dir.path()), ["b", "c", "d"]);
        assert_eq!(sweep(&folder, now, day * 7, 80).unwrap(), 1);
        assert_eq!(files(dir.path()), ["c", "d"]);
        assert_eq!(sweep(&folder, now, day * 7, 80).unwrap(), 0);
    }

    #[tokio::test]
    async fn a_picture_made_again_is_young_again() {
        let dir = tempfile::tempdir().unwrap();
        let pictures = Pictures::new(dir.path());
        let once = || ToolOutput::ok("").with_images(vec![picture("p", "image/png", PNG)]);
        let kept = keep(Some(&pictures), once()).await;
        let path = dir.path().join(FOLDER).join(kept.images[0].file.as_ref().unwrap());
        let old = SystemTime::now() - Duration::from_secs(6 * 86_400);
        fs::OpenOptions::new().write(true).open(&path).unwrap().set_modified(old).unwrap();
        keep(Some(&pictures), once()).await;
        assert!(fs::metadata(&path).unwrap().modified().unwrap() > old + Duration::from_secs(86_400));
        assert_eq!(fs::read(&path).unwrap(), PNG);
    }

    /// Answers nothing and keeps the last request.
    struct Listener(Mutex<Option<ChatRequest>>);

    #[async_trait]
    impl Provider for Listener {
        fn id(&self) -> &'static str {
            "listener"
        }

        async fn stream(&self, req: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
            *self.0.lock().unwrap() = Some(req);
            Ok(futures::stream::empty().boxed())
        }
    }

    #[tokio::test]
    async fn a_request_gets_its_bytes_as_it_goes_out() {
        let dir = tempfile::tempdir().unwrap();
        let pictures = Pictures::new(dir.path());
        let kept = keep(Some(&pictures), ToolOutput::ok("").with_images(vec![picture("here", "image/png", PNG)])).await;
        let here = kept.images[0].clone();
        let gone = Picture { file: Some(format!("{}.png", "0".repeat(64))), label: "gone".into(), ..here.clone() };
        let inner = Arc::new(Listener(Mutex::new(None)));
        let provider = ShowPictures::new(Arc::clone(&inner) as Arc<dyn Provider>, pictures);
        let req = ChatRequest {
            model: "m".into(),
            system: String::new(),
            messages: vec![ChatMessage::User {
                content: vec![ContentPart::Picture(here.clone()), ContentPart::Picture(gone.clone())],
            }],
            tools: Vec::new(),
            max_tokens: None,
            temperature: None,
            tool_choice: andaime_core::ToolChoice::Auto,
        };
        drop(provider.stream(req, CancellationToken::new()).await.unwrap());
        let sent = inner.0.lock().unwrap().take().unwrap();
        let ChatMessage::User { content } = &sent.messages[0] else { panic!() };
        assert_eq!(content[0], ContentPart::Picture(Picture { data_base64: BASE64.encode(PNG), ..here }));
        assert_eq!(content[1], ContentPart::Picture(gone), "the wire sends its line");
    }
}
