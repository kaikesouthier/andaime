//! The mirror of the package registries: what npm and pip fetch in a sandbox comes from the
//! worker's disk after the first time.
//!
//! - **Why:** every checkout installs its packages anew, and a sandbox forgets what it fetched. On
//!   a worker with a dozen checks an hour that was the same gigabytes over and over, and where the
//!   line was slow, checks ran out of their time over it.
//! - **Nobody writes to it but the worker.** A sandbox asks for a package by its address at the
//!   registry, and the worker fetches that itself, over HTTPS, from the registry alone. No agent
//!   can lay anything here that another agent or the merge gate would then install.
//! - **Reached through the listener of the relay** ([`crate::services`]) at the address of
//!   Docker's bridge, so only by sandboxes on the `default` network. One on the `proxy` network has
//!   its allowed sites and nothing else; one on `none` has nothing.
//! - **Told by files, not by variables:** npm's global settings and pip's (`/etc/pip.conf`) name
//!   the mirror. A project that names a registry of its own, in its `.npmrc` or a requirements
//!   file, still gets that one.
//! - **Nothing of it shows in a project's files.** npm writes a package's address into its lock file
//!   as the registry gives it, so that is left as it is; npm asks the mirror all the same. pnpm
//!   notes each address that is not below the registry it is told to use, so its lists name the
//!   mirror, and its lock file names none.
//!
//! Files of a version are kept for good, lists of versions for some minutes; what nobody wanted
//! for longest goes when the disk needs the room ([`shelf`]).

mod shelf;

use hyper::body::Bytes;
use hyper::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HOST, USER_AGENT};
use hyper::{HeaderMap, Method, Response, StatusCode, Uri};
use shelf::{Found, Keep, Order, Shelf};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc;

/// The folder in the worker's data directory with the kept files.
const DIR: &str = "packages";
/// The folder in it with the settings that sandboxes mount.
const SETTINGS_DIR: &str = "settings";
/// Where a sandbox has npm's settings.
pub(crate) const NPM_SETTINGS: &str = "/opt/andaime/packages/npmrc";
/// Where a sandbox has pip's: those of the whole system, which a user's or a project's go before.
pub(crate) const PIP_SETTINGS: &str = "/etc/pip.conf";
/// npm's and pip's files in a folder of settings.
pub(crate) const NPM_FILE: &str = "npmrc";
pub(crate) const PIP_FILE: &str = "pip.conf";

const NPM: &str = "/npm/";
const PYPI_LISTS: &str = "/pypi/simple/";
const PYPI_FILES: &str = "/pypi/files/";
/// npm's own short lists: a tenth of the long ones.
const NPM_SHORT: &str = "application/vnd.npm.install-v1+json";
const PYPI_JSON: &str = "application/vnd.pypi.simple.v1+json";
/// The most bytes of a path behind a registry's.
const MOST_PATH: usize = 1024;
/// The largest question to `npm audit`'s address, and the largest answer to what is only passed on.
pub(crate) const MOST_ASKED: usize = 8 << 20;
const MOST_PASSED: usize = 32 << 20;
/// A source that sends nothing for so long is gone.
const SILENT_FOR: Duration = Duration::from_secs(60);
const CONNECT_WITHIN: Duration = Duration::from_secs(15);

/// Where the packages come from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sources {
    npm: String,
    pypi: String,
    pypi_files: String,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            npm: "https://registry.npmjs.org".to_owned(),
            pypi: "https://pypi.org".to_owned(),
            pypi_files: "https://files.pythonhosted.org".to_owned(),
        }
    }
}

/// Why somebody does not get what they asked for: the source's own answer, or ours.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{why}")]
pub(crate) struct Missed {
    pub(crate) status: u16,
    pub(crate) why: String,
}

impl Missed {
    fn unreachable(why: &str) -> Self {
        Self { status: 502, why: format!("the worker's package mirror: {why}") }
    }

    fn gone(error: &reqwest::Error) -> Self {
        // The error's own text names the address and not the reason, which lies below it.
        let mut why = error.to_string();
        let mut below = std::error::Error::source(error);
        while let Some(cause) = below {
            why = format!("{why}: {cause}");
            below = cause.source();
        }
        Self::unreachable(&why)
    }

    /// Whether the source said no, rather than nothing or "not now".
    fn is_final(&self) -> bool {
        (400..500).contains(&self.status) && !matches!(self.status, 408 | 425 | 429)
    }
}

/// What a request comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Wanted {
    /// A file or a list to keep.
    Kept(Order),
    /// An answer for this one alone, such as a search or an audit.
    Passed(String),
}

/// The body of an answer of the mirror.
#[derive(Debug)]
pub(crate) enum Served {
    Whole(Bytes),
    Pieces(mpsc::Receiver<Result<Bytes, Missed>>, Option<u64>),
}

/// A worker's mirror.
#[derive(Debug)]
pub(crate) struct Packages {
    dir: PathBuf,
    sources: Sources,
    /// Opened when first needed. None when its folder cannot be used.
    shelf: OnceLock<Option<Arc<Shelf>>>,
}

impl Packages {
    /// The mirror whose files are in `data_dir`.
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self { dir: data_dir.join(DIR), sources: Sources::default(), shelf: OnceLock::new() }
    }

    /// Whether `uri` is one of the mirror's addresses.
    pub(crate) fn has(uri: &Uri) -> bool {
        uri.authority().is_none() && [NPM, PYPI_LISTS, PYPI_FILES].iter().any(|p| uri.path().starts_with(p))
    }

    fn shelf(&self) -> Option<&Arc<Shelf>> {
        let open = || {
            let client = reqwest::Client::builder()
                .user_agent(concat!("andaime/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(CONNECT_WITHIN)
                .read_timeout(SILENT_FOR)
                // Kept as they come, and served to whoever takes them so.
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .build()
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            Shelf::open(&self.dir, client)
        };
        let opened = self.shelf.get_or_init(|| match open() {
            Ok(shelf) => Some(Arc::new(shelf)),
            Err(error) => {
                tracing::warn!(%error, dir = %self.dir.display(), "no package mirror: sandboxes ask the registries");
                None
            }
        });
        opened.as_ref()
    }

    /// Lets go of the kept package files nobody wanted for longest when the disk needs the room.
    pub(crate) async fn trim(&self) {
        if self.dir.is_dir()
            && let Some(shelf) = self.shelf()
        {
            shelf.sweep().await;
        }
    }

    /// The folder with the settings that send npm and pip to the mirror at `base`, such as
    /// `http://172.17.0.1:7311`; written if it is not there yet. None without a mirror.
    pub(crate) fn settings_for(&self, base: &str) -> Option<PathBuf> {
        self.shelf()?;
        let at = base.strip_prefix("http://")?;
        let host = at.rsplit_once(':').map_or(at, |(host, _)| host);
        let dir = self.dir.join(SETTINGS_DIR).join(at.replace(|c: char| !c.is_ascii_alphanumeric() && c != '.', "-"));
        let files = [
            (NPM_FILE, format!("registry={base}{NPM}\n")),
            (PIP_FILE, format!("[global]\nindex-url = {base}{PYPI_LISTS}\ntrusted-host = {host}\n")),
        ];
        let write = || {
            std::fs::create_dir_all(&dir)?;
            for (name, text) in &files {
                let path = dir.join(name);
                // Containers have it mounted: it is not written again while it is right.
                if std::fs::read_to_string(&path).is_ok_and(|there| there == *text) {
                    continue;
                }
                std::fs::write(&path, text)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
                }
            }
            Ok::<_, std::io::Error>(())
        };
        match write() {
            Ok(()) => Some(dir),
            Err(error) => {
                tracing::warn!(%error, dir = %dir.display(), "the package mirror's settings cannot be written");
                None
            }
        }
    }

    /// The mirror's answer to a request; `asked` is its body, for what may have one.
    pub(crate) async fn answer(
        &self,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
        asked: Bytes,
    ) -> Response<Served> {
        match self.serve(method, uri, headers, asked).await {
            Ok(response) => response,
            Err(missed) => {
                let mut response = Response::new(Served::Whole(missed.why.into()));
                *response.status_mut() = StatusCode::from_u16(missed.status).unwrap_or(StatusCode::BAD_GATEWAY);
                response
            }
        }
    }

    async fn serve(
        &self,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
        asked: Bytes,
    ) -> Result<Response<Served>, Missed> {
        let shelf = self.shelf().ok_or_else(|| Missed::unreachable("it has no folder to keep anything in"))?;
        let wanted = self
            .sources
            .wanted(uri, headers)
            .ok_or_else(|| Missed { status: 404, why: "the worker's package mirror has no such address".to_owned() })?;
        match wanted {
            Wanted::Kept(order) if matches!(*method, Method::GET | Method::HEAD) => {
                let Found { about, pieces } = shelf.get(&order).await?;
                let mut response = Response::new(Served::Pieces(pieces, about.length));
                let fields = [
                    (CONTENT_TYPE, about.content_type),
                    (CONTENT_ENCODING, about.encoding),
                    (CONTENT_LENGTH, about.length.map(|n| n.to_string()).unwrap_or_default()),
                ];
                for (name, value) in fields {
                    if let Some(value) = value.parse().ok().filter(|_| !value.is_empty()) {
                        response.headers_mut().insert(name, value);
                    }
                }
                Ok(response)
            }
            Wanted::Passed(url) if matches!(*method, Method::GET | Method::POST) => {
                pass(shelf.client(), method, &url, headers, asked).await
            }
            Wanted::Kept(_) | Wanted::Passed(_) => Err(Missed {
                status: 405,
                why: "the worker's package mirror only reads; name the registry itself to write to it".to_owned(),
            }),
        }
    }
}

impl Sources {
    /// What a request for `uri` asks for, if it is one the mirror knows.
    fn wanted(&self, uri: &Uri, headers: &HeaderMap) -> Option<Wanted> {
        let field = |name| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let (path, accept) = (uri.path(), field(ACCEPT));
        let gzip = field(ACCEPT_ENCODING).contains("gzip");
        let order = |url: String, accept, keep| Order { url, accept, gzip: false, keep, change: None };
        if let Some(rest) = path.strip_prefix(NPM).and_then(clean) {
            let url = format!("{}/{rest}", self.npm);
            if rest.starts_with("-/") {
                return Some(Wanted::Passed(uri.query().map_or(url.clone(), |query| format!("{url}?{query}"))));
            }
            if uri.query().is_some() {
                return None;
            }
            if rest.contains("/-/") {
                return Some(Wanted::Kept(order(url, "*/*", Keep::ForGood)));
            }
            let accept = if accept.contains(NPM_SHORT) { NPM_SHORT } else { "application/json" };
            let list = order(url, accept, Keep::Minutes);
            let own = field(USER_AGENT).starts_with("pnpm/").then(|| field(HOST)).filter(|host| is_host(host));
            return Some(Wanted::Kept(match own {
                Some(host) => {
                    let tarball = |base: &str| format!("\"tarball\":\"{base}/");
                    let ours = format!("http://{host}{}", NPM.trim_end_matches('/'));
                    Order { change: Some((tarball(&self.npm), tarball(&ours))), ..list }
                }
                None => Order { gzip, ..list },
            }));
        }
        if uri.query().is_some() {
            return None;
        }
        if let Some(rest) = path.strip_prefix(PYPI_FILES).and_then(clean) {
            return Some(Wanted::Kept(order(format!("{}/{rest}", self.pypi_files), "*/*", Keep::ForGood)));
        }
        let rest = path.strip_prefix(PYPI_LISTS).and_then(clean)?;
        let accept = if accept.contains(PYPI_JSON) { PYPI_JSON } else { "text/html" };
        let list = order(format!("{}/simple/{rest}", self.pypi), accept, Keep::Minutes);
        // The files are on a host of their own. An address without one is below the list's.
        let change = Some((format!("{}/", self.pypi_files), PYPI_FILES.to_owned()));
        Some(Wanted::Kept(Order { change, ..list }))
    }
}

/// `rest` if it can be the path of a package: nothing that leads elsewhere.
fn clean(rest: &str) -> Option<&str> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"@%._~!$&'()*+,;=:-/".contains(&b);
    let steps =
        |part: &str| part.is_empty() || part.chars().all(|c| c == '.') || part.to_ascii_lowercase().contains("%2e");
    // A list of PyPI ends with a slash.
    let named = rest.strip_suffix('/').unwrap_or(rest);
    (rest.len() <= MOST_PATH && rest.bytes().all(plain) && !named.split('/').any(steps)).then_some(rest)
}

/// Whether a `Host` field is an address and nothing else.
fn is_host(host: &str) -> bool {
    !host.is_empty() && host.len() <= 64 && host.bytes().all(|b| b.is_ascii_alphanumeric() || b".:-".contains(&b))
}

/// Asks `url` for this one caller, and gives the answer whole.
async fn pass(
    client: &reqwest::Client,
    method: &Method,
    url: &str,
    headers: &HeaderMap,
    asked: Bytes,
) -> Result<Response<Served>, Missed> {
    let method = if *method == Method::POST { reqwest::Method::POST } else { reqwest::Method::GET };
    let mut ask = client.request(method, url).body(asked);
    // A key for the registry, or whatever else the caller sends, stays here.
    for name in [ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, CONTENT_ENCODING] {
        if let Some(value) = headers.get(&name) {
            ask = ask.header(name.as_str(), value.as_bytes());
        }
    }
    let mut answer = ask.send().await.map_err(|e| Missed::gone(&e))?;
    let mut whole = Vec::new();
    while let Some(piece) = answer.chunk().await.map_err(|e| Missed::gone(&e))? {
        whole.extend_from_slice(&piece);
        if whole.len() > MOST_PASSED {
            return Err(Missed::unreachable("the answer is too long"));
        }
    }
    let mut response = Response::new(Served::Whole(whole.into()));
    *response.status_mut() = StatusCode::from_u16(answer.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    for name in [CONTENT_TYPE, CONTENT_ENCODING] {
        let value =
            answer.headers().get(name.as_str()).and_then(|v| hyper::header::HeaderValue::from_bytes(v.as_bytes()).ok());
        if let Some(value) = value {
            response.headers_mut().insert(name, value);
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests;
