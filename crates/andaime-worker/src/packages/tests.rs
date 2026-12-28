use super::*;
use crate::services::Relay;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, header::HeaderValue};
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use tokio::sync::Notify;

/// A registry: what it has, what it was asked, and how it feels.
#[derive(Default)]
struct Registry {
    asked: Mutex<Vec<String>>,
    /// Answers with this instead of what it has.
    fails_with: AtomicU16,
    /// Half of a package comes, and the rest when this is told.
    rest: Option<Notify>,
    /// Says that a package is longer than it is.
    breaks_off: bool,
    closed: AtomicUsize,
}

const PACKAGE: &[u8] = b"first half, second half";

impl Registry {
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    async fn answer(self: Arc<Self>, request: Request<Incoming>) -> Response<Served> {
        let field = |name: &str| request.headers().get(name).map_or("-", |v| v.to_str().unwrap()).to_owned();
        let line =
            format!("{} {} accept={} key={}", request.method(), request.uri(), field("accept"), field("authorization"));
        self.asked.lock().unwrap().push(line);
        let fails_with = self.fails_with.load(Ordering::Relaxed);
        if fails_with != 0 {
            let mut answer = Response::new(Served::Whole("not today".into()));
            *answer.status_mut() = StatusCode::from_u16(fails_with).unwrap();
            return answer;
        }
        let path = request.uri().path();
        if path.ends_with(".tgz") || path.starts_with("/packages/") {
            let (half, rest) = PACKAGE.split_at(12);
            let (pieces, taken) = mpsc::channel(4);
            pieces.send(Ok(Bytes::from_static(half))).await.unwrap();
            let own = Arc::clone(&self);
            tokio::spawn(async move {
                if let Some(told) = &own.rest {
                    told.notified().await;
                }
                if !own.breaks_off {
                    let _ = pieces.send(Ok(Bytes::from_static(rest))).await;
                }
                own.closed.fetch_add(1, Ordering::Relaxed);
            });
            let mut answer = Response::new(Served::Pieces(taken, None));
            answer.headers_mut().insert(CONTENT_LENGTH, HeaderValue::from(PACKAGE.len()));
            return answer;
        }
        if path == "/gone" {
            let mut answer = Response::new(Served::Whole(r#"{"error":"Not found"}"#.into()));
            *answer.status_mut() = StatusCode::NOT_FOUND;
            return answer;
        }
        if field("if-none-match") == "\"one\"" {
            let mut answer = Response::new(Served::Whole(Bytes::new()));
            *answer.status_mut() = StatusCode::NOT_MODIFIED;
            return answer;
        }
        let host = field("host");
        let list = format!(
            r#"{{"dist":{{"tarball":"http://{host}/left/-/left-1.0.0.tgz"}},"href":"http://{host}/packages/a.whl#sha256=1"}}"#
        );
        let mut answer = Response::new(Served::Whole(list.into()));
        answer.headers_mut().insert("etag", HeaderValue::from_static("\"one\""));
        answer.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        answer
    }

    /// Serves it, and gives the mirror in `dir` that fetches from it.
    async fn mirrored(self: &Arc<Self>, dir: &Path) -> Packages {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let registry = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let registry = Arc::clone(&registry);
                let service = service_fn(move |request| {
                    let registry = Arc::clone(&registry);
                    async move { Ok::<_, Infallible>(registry.answer(request).await.map(crate::services::Answer::from)) }
                });
                tokio::spawn(
                    hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service),
                );
            }
        });
        let sources = Sources { npm: at.clone(), pypi: at.clone(), pypi_files: at };
        Packages { sources, ..Packages::new(dir) }
    }
}

/// What `packages` answers to somebody who sends `headers`.
async fn asks(packages: &Packages, path: &str, headers: &[(&str, &str)]) -> (u16, HeaderMap, Result<String, String>) {
    let mut fields = HeaderMap::new();
    for (name, value) in headers {
        fields.insert(hyper::header::HeaderName::from_bytes(name.as_bytes()).unwrap(), value.parse().unwrap());
    }
    let answer = packages.answer(&Method::GET, &path.parse().unwrap(), &fields, Bytes::new()).await;
    let (head, body) = answer.into_parts();
    let text = match body {
        Served::Whole(bytes) => Ok(String::from_utf8(bytes.to_vec()).unwrap()),
        Served::Pieces(mut pieces, _) => {
            let mut all = Ok(String::new());
            while let Some(piece) = pieces.recv().await {
                match (piece, &mut all) {
                    (Ok(piece), Ok(all)) => all.push_str(std::str::from_utf8(&piece).unwrap()),
                    (Err(missed), _) => all = Err(missed.why),
                    (Ok(_), Err(_)) => {}
                }
            }
            all
        }
    };
    (head.status.as_u16(), head.headers, text)
}

async fn gets(packages: &Packages, path: &str) -> (u16, String) {
    let (status, _, text) = asks(packages, path, &[]).await;
    (status, text.unwrap())
}

fn package() -> String {
    String::from_utf8(PACKAGE.to_vec()).unwrap()
}

#[tokio::test]
async fn a_package_is_fetched_once_and_comes_from_the_disk_after_that() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(Registry::default());
    let packages = registry.mirrored(dir.path()).await;
    let path = "/npm/@scope/left/-/left-1.0.0.tgz";
    for _ in 0..2 {
        let (status, headers, text) = asks(&packages, path, &[("authorization", "Bearer secret")]).await;
        assert_eq!((status, text), (200, Ok(package())));
        assert_eq!(headers[CONTENT_LENGTH], PACKAGE.len().to_string());
    }
    assert_eq!(registry.asked(), ["GET /@scope/left/-/left-1.0.0.tgz accept=*/* key=-"], "and no key goes along");

    // A worker that starts again has it still, and nothing of what was not finished.
    let shelf = dir.path().join(DIR);
    std::fs::write(shelf.join("abc.7.part"), "half").unwrap();
    std::fs::write(shelf.join("def.json"), "{}").unwrap();
    let again = Packages { sources: packages.sources.clone(), ..Packages::new(dir.path()) };
    assert_eq!(gets(&again, path).await, (200, package()));
    assert_eq!(registry.asked().len(), 1);
    assert_eq!(std::fs::read_dir(&shelf).unwrap().count(), 2, "the package and what is known about it");
}

#[tokio::test]
async fn whoever_wants_what_is_on_its_way_reads_along() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(Registry { rest: Some(Notify::new()), ..Registry::default() });
    let packages = registry.mirrored(dir.path()).await;
    let path: Uri = "/npm/left/-/left-1.0.0.tgz".parse().unwrap();
    let mut readers = Vec::new();
    for _ in 0..3 {
        let answer = packages.answer(&Method::GET, &path, &HeaderMap::new(), Bytes::new()).await;
        let Served::Pieces(mut pieces, length) = answer.into_body() else { panic!("a file comes in pieces") };
        assert_eq!(length, Some(PACKAGE.len() as u64));
        assert_eq!(pieces.recv().await.unwrap().unwrap(), "first half, ", "before the rest is there");
        readers.push(pieces);
    }
    // One of them leaves, and the download goes on.
    readers.pop();
    registry.rest.as_ref().unwrap().notify_one();
    for mut pieces in readers {
        assert_eq!(pieces.recv().await.unwrap().unwrap(), "second half");
        assert!(pieces.recv().await.is_none());
    }
    assert_eq!(registry.asked().len(), 1);
}

#[tokio::test]
async fn an_old_list_is_asked_for_again_and_serves_while_the_registry_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(Registry::default());
    let packages = registry.mirrored(dir.path()).await;
    let (status, first) = gets(&packages, "/npm/left").await;
    assert_eq!((status, gets(&packages, "/npm/left").await.1), (200, first.clone()));
    assert_eq!(registry.asked().len(), 1, "some minutes it is good as it is");

    packages.shelf().unwrap().age();
    assert_eq!(gets(&packages, "/npm/left").await, (200, first.clone()));
    assert_eq!(registry.asked().len(), 2, "the registry says that nothing changed");
    assert_eq!(gets(&packages, "/npm/left").await, (200, first.clone()));
    assert_eq!(registry.asked().len(), 2, "and so it is new again");

    packages.shelf().unwrap().age();
    registry.fails_with.store(503, Ordering::Relaxed);
    assert_eq!(gets(&packages, "/npm/left").await, (200, first));
    assert_eq!(gets(&packages, "/npm/right").await, (503, "not today".to_owned()), "there is no older one");
    registry.fails_with.store(0, Ordering::Relaxed);
    assert_eq!(gets(&packages, "/npm/right").await.0, 200);
    assert_eq!(gets(&packages, "/npm/gone").await, (404, r#"{"error":"Not found"}"#.to_owned()));
}

#[tokio::test]
async fn half_a_package_is_an_error_and_is_not_kept() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(Registry { breaks_off: true, ..Registry::default() });
    let packages = registry.mirrored(dir.path()).await;
    for asked in 1..=2 {
        let (_, _, text) = asks(&packages, "/npm/left/-/left-1.0.0.tgz", &[]).await;
        assert!(text.is_err(), "{text:?}");
        assert_eq!(registry.asked().len(), asked);
    }
}

#[tokio::test]
async fn what_nobody_wanted_for_longest_makes_room() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(Registry::default());
    let packages = registry.mirrored(dir.path()).await;
    let shelf = Shelf::open(&dir.path().join(DIR), reqwest::Client::new()).unwrap();
    // Room for two.
    packages.shelf.set(Some(Arc::new(shelf.with_room(PACKAGE.len() as u64 * 5 / 2)))).unwrap();
    let path = |name: &str| format!("/npm/{name}/-/{name}-1.0.0.tgz");
    for name in ["one", "two", "one", "three"] {
        assert_eq!(gets(&packages, &path(name)).await.0, 200);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(registry.asked().len(), 3);
    assert_eq!(gets(&packages, &path("one")).await.0, 200);
    assert_eq!(registry.asked().len(), 3, "it was wanted since");
    assert_eq!(gets(&packages, &path("two")).await.0, 200);
    assert_eq!(registry.asked().len(), 4, "it had to go");
}

#[tokio::test]
async fn lists_name_the_mirror_only_where_no_lock_file_would_say_so() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(Registry::default());
    let packages = registry.mirrored(dir.path()).await;
    let at = &packages.sources.npm;
    let npm = asks(&packages, "/npm/left", &[("user-agent", "npm/10.9.9 node/v22"), ("host", "10.0.0.1:7311")]).await.2;
    assert!(npm.unwrap().contains(&format!(r#""tarball":"{at}/left/-/left-1.0.0.tgz""#)), "npm's lock file keeps it");
    let pnpm = asks(&packages, "/npm/left", &[("user-agent", "pnpm/10.1.0 npm/?"), ("host", "10.0.0.1:7311")]).await.2;
    assert!(pnpm.unwrap().contains(r#""tarball":"http://10.0.0.1:7311/npm/left/-/left-1.0.0.tgz""#));
    let pip = gets(&packages, "/pypi/simple/a/").await.1;
    assert!(pip.contains(r#""href":"/pypi/files/packages/a.whl#sha256=1""#), "{pip}");
    assert_eq!(gets(&packages, "/pypi/files/packages/a.whl").await, (200, package()));
}

#[test]
fn only_packages_have_an_address() {
    let sources = Sources::default();
    let wanted = |path: &str, headers: &[(&'static str, &str)]| {
        let headers =
            headers.iter().map(|(n, v)| (n.parse::<hyper::header::HeaderName>().unwrap(), v.parse().unwrap()));
        sources.wanted(&path.parse().unwrap(), &headers.collect())
    };
    let Some(Wanted::Kept(list)) = wanted("/npm/@types%2fnode", &[("accept-encoding", "gzip, br")]) else {
        panic!("a list is kept")
    };
    assert_eq!(list.url, "https://registry.npmjs.org/@types%2fnode");
    assert_eq!((list.keep, list.gzip, list.accept), (Keep::Minutes, true, "application/json"));
    let Some(Wanted::Kept(short)) = wanted("/npm/next", &[("accept", &format!("{NPM_SHORT}; q=1.0, */*"))]) else {
        panic!("a list is kept")
    };
    assert_eq!(short.accept, NPM_SHORT);
    let Some(Wanted::Kept(file)) = wanted("/npm/next/-/next-15.1.0.tgz", &[]) else { panic!("a file is kept") };
    assert_eq!(file.keep, Keep::ForGood);
    let search = Wanted::Passed("https://registry.npmjs.org/-/v1/search?text=a".to_owned());
    assert_eq!(wanted("/npm/-/v1/search?text=a", &[]), Some(search));
    let Some(Wanted::Kept(pip)) = wanted("/pypi/simple/ruff/", &[("accept", &format!("{PYPI_JSON}, text/html"))])
    else {
        panic!("a list is kept")
    };
    assert_eq!((pip.url.as_str(), pip.accept), ("https://pypi.org/simple/ruff/", PYPI_JSON));

    let long = format!("/npm/{}", "a".repeat(MOST_PATH + 1));
    let wrong = [
        "/npm/",
        "/npm/../x",
        "/npm/a/%2E%2e/b",
        "/npm//a",
        "/npm/a?write=true",
        "/pypi/simple/a/?x=1",
        "/pypi/files/a/./b",
        "/other/a",
        long.as_str(),
    ];
    for path in wrong {
        assert_eq!(wanted(path, &[]), None, "{path}");
    }
}

#[test]
fn the_settings_name_the_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let packages = Packages::new(dir.path());
    let folder = packages.settings_for("http://172.17.0.1:7311").unwrap();
    let read = |name: &str| std::fs::read_to_string(folder.join(name)).unwrap();
    assert_eq!(read(NPM_FILE), "registry=http://172.17.0.1:7311/npm/\n");
    let pip = "[global]\nindex-url = http://172.17.0.1:7311/pypi/simple/\ntrusted-host = 172.17.0.1\n";
    assert_eq!(read(PIP_FILE), pip);
    assert_eq!(packages.settings_for("http://172.17.0.1:7311").as_ref(), Some(&folder));
    assert_ne!(packages.settings_for("http://172.18.0.1:7311"), Some(folder));
}

#[tokio::test]
async fn the_relay_serves_it_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(Registry::default());
    let relay = Relay::mirroring(registry.mirrored(dir.path()).await);
    let base = relay.on_loopback().await.unwrap();
    let client = reqwest::Client::new();
    for _ in 0..2 {
        let answer = client.get(format!("{base}/npm/left/-/left-1.0.0.tgz")).send().await.unwrap();
        assert_eq!((answer.status().as_u16(), answer.content_length()), (200, Some(PACKAGE.len() as u64)));
        assert_eq!(answer.bytes().await.unwrap(), PACKAGE);
    }
    assert_eq!(registry.asked().len(), 1);
    let head = client.head(format!("{base}/npm/left/-/left-1.0.0.tgz")).send().await.unwrap();
    assert_eq!((head.status().as_u16(), head.headers()["content-length"].to_str().unwrap()), (200, "23"));

    let audit = format!("{base}/npm/-/npm/v1/security/advisories/bulk");
    let audit = client.post(audit).header("authorization", "Bearer secret").body("{}").send().await.unwrap();
    assert_eq!(audit.status().as_u16(), 200);
    assert_eq!(registry.asked()[1], "POST /-/npm/v1/security/advisories/bulk accept=*/* key=-");
    let put = client.put(format!("{base}/npm/left")).body("{}").send().await.unwrap();
    assert_eq!(put.status().as_u16(), 405, "it only reads");

    // A file that breaks off is no whole file to whoever fetches it.
    let broken = Arc::new(Registry { breaks_off: true, ..Registry::default() });
    let dir = tempfile::tempdir().unwrap();
    let relay = Relay::mirroring(broken.mirrored(dir.path()).await);
    let base = relay.on_loopback().await.unwrap();
    let answer = client.get(format!("{base}/npm/left/-/left-1.0.0.tgz")).send().await.unwrap();
    assert!(answer.bytes().await.is_err());
}
