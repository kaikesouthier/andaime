//! The questions every sandboxed call asks Docker, sent straight to its socket: is the image and
//! the container there, freeze it, what runs in it, thaw it. A `docker` process for each of them
//! took a call longer than most commands do, and a busy machine starts processes slowly.
//!
//! The answer is what the CLI would have printed, so nobody else has to know. Whatever is not a
//! plain yes (no socket, another status, an unknown answer) is left to the CLI, which asks again
//! and says it in its own words: none of these commands does harm when it is sent twice.

use crate::docker::Ran;
use hyper::body::Body as _;
use hyper::header::HOST;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use tokio::io::{AsyncRead, AsyncWrite};

/// Where Docker listens unless it is told otherwise.
const SOCKET: &str = "/var/run/docker.sock";
/// The most bytes read of an answer.
const MAX_ANSWER: usize = 4 << 20;

/// The socket the `docker` CLI would use, given the worker's variables, if it is one on this
/// machine. A context can name any other place: then only the CLI knows.
pub(crate) fn socket(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name: &str| var(name).filter(|value| !value.is_empty());
    if ["DOCKER_CONTEXT", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH"].into_iter().any(|name| var(name).is_some()) {
        return None;
    }
    if let Some(host) = var("DOCKER_HOST") {
        return host.to_str()?.strip_prefix("unix://").map(PathBuf::from);
    }
    let config = var("DOCKER_CONFIG").map(PathBuf::from).or_else(|| Some(Path::new(&var("HOME")?).join(".docker")));
    if let Some(config) = config {
        match std::fs::read_to_string(config.join("config.json")) {
            Ok(text) if text.contains("currentContext") => return None,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return None,
            _ => {}
        }
    }
    Some(PathBuf::from(SOCKET))
}

/// What an answer is made into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wants {
    /// The object, in a list as `docker inspect` prints it.
    Object,
    /// Nothing but that it was done.
    Done,
    /// The table of `docker top`.
    Table,
}

/// The request for `docker <args>`, if it is one of those sent here.
fn request_of(args: &[String]) -> Option<(Method, String, Wants)> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Some(match args.as_slice() {
        ["image", "inspect", image] => (Method::GET, format!("/images/{}/json", name(image)?), Wants::Object),
        ["container", "inspect", it] => (Method::GET, format!("/containers/{}/json", name(it)?), Wants::Object),
        ["pause", it] => (Method::POST, format!("/containers/{}/pause", name(it)?), Wants::Done),
        ["unpause", it] => (Method::POST, format!("/containers/{}/unpause", name(it)?), Wants::Done),
        ["top", it, columns @ ..] => {
            let plain = |c: &&str| c.bytes().all(|b| b.is_ascii_alphanumeric() || b"-,".contains(&b));
            if !columns.iter().all(plain) {
                return None;
            }
            (Method::GET, format!("/containers/{}/top?ps_args={}", name(it)?, columns.join("%20")), Wants::Table)
        }
        _ => return None,
    })
}

/// `name`, if it can stand in an address as it is.
fn name(name: &str) -> Option<&str> {
    let plain = name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:/@-".contains(&b));
    (plain && name.starts_with(|c: char| c.is_ascii_alphanumeric()) && !name.contains("..")).then_some(name)
}

/// What `docker <args>` would print, asked at `socket`. `None`: ask the CLI.
pub(crate) async fn answer(socket: &Path, args: &[String]) -> Option<Ran> {
    let (method, address, wants) = request_of(args)?;
    let stream = open(socket).await?;
    match ask(stream, method, &address).await {
        Ok((status, body)) => {
            let ran = read(status, &body, wants);
            if ran.is_none() {
                tracing::debug!(%address, %status, "docker did not plainly answer; asking its CLI");
            }
            ran
        }
        Err(error) => {
            tracing::debug!(%address, %error, "docker's socket gave no answer; asking its CLI");
            None
        }
    }
}

#[cfg(unix)]
async fn open(socket: &Path) -> Option<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(socket).await.ok()
}

/// Never: there are no sandboxes here.
#[cfg(not(unix))]
fn open(_: &Path) -> std::future::Ready<Option<tokio::io::DuplexStream>> {
    std::future::ready(None)
}

/// One request on a connection of its own, and the whole answer, up to [`MAX_ANSWER`].
async fn ask<S>(stream: S, method: Method, address: &str) -> Result<(StatusCode, Vec<u8>), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let failed = |e: hyper::Error| e.to_string();
    let request = Request::builder()
        .method(method)
        .uri(address)
        .header(HOST, "docker")
        .body(String::new())
        .map_err(|e| e.to_string())?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.map_err(failed)?;
    let answered = async move {
        let answer = sender.send_request(request).await.map_err(failed)?;
        let status = answer.status();
        let (mut body, mut read) = (answer.into_body(), Vec::new());
        while let Some(frame) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
            // Anything else is trailers.
            let Ok(bytes) = frame.map_err(failed)?.into_data() else { continue };
            read.extend_from_slice(&bytes);
            if read.len() > MAX_ANSWER {
                return Err("the answer is too long".to_owned());
            }
        }
        Ok((status, read))
    };
    // The connection moves the bytes, and ends once the answer is read and its sender gone.
    let (answered, _) = tokio::join!(answered, connection);
    answered
}

/// The CLI's output for an answer, if it is a plain yes.
fn read(status: StatusCode, body: &[u8], wants: Wants) -> Option<Ran> {
    let stdout = match (wants, status) {
        (Wants::Done, StatusCode::NO_CONTENT) => String::new(),
        (Wants::Object, StatusCode::OK) => {
            let found: Value = serde_json::from_slice(body).ok().filter(Value::is_object)?;
            json!([found]).to_string()
        }
        (Wants::Table, StatusCode::OK) => {
            let found: Value = serde_json::from_slice(body).ok()?;
            let line = |cells: &Value| {
                let cells: Option<Vec<&str>> = cells.as_array()?.iter().map(Value::as_str).collect();
                Some(cells?.join("\t"))
            };
            let mut lines = vec![line(found.get("Titles")?)?];
            for process in found.get("Processes")?.as_array()? {
                lines.push(line(process)?);
            }
            lines.join("\n")
        }
        _ => return None,
    };
    Some(Ran { code: Some(0), stdout, stderr: String::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::parse_first;
    use crate::sandbox::{agents_processes, top_args};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    /// Reads one request from `stream`, answers it with `status` and `body` in two chunks, and
    /// returns its first line.
    async fn serve<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, status: &str, body: &str) -> String {
        let (mut read, mut buf) = (Vec::new(), [0_u8; 512]);
        while !read.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0, "the request ended early");
            read.extend_from_slice(&buf[..n]);
        }
        let mut answer = format!("HTTP/1.1 {status}\r\n");
        if !status.starts_with("204") {
            answer += "Transfer-Encoding: chunked\r\n";
        }
        answer += "\r\n";
        let (a, b) = body.split_at(body.len() / 2);
        for part in [a, b].into_iter().filter(|p| !p.is_empty()) {
            answer += &format!("{:x}\r\n{part}\r\n", part.len());
        }
        if !status.starts_with("204") {
            answer += "0\r\n\r\n";
        }
        stream.write_all(answer.as_bytes()).await.unwrap();
        String::from_utf8(read).unwrap().lines().next().unwrap().to_owned()
    }

    async fn asked(words: &[&str], status: &str, body: &str) -> (String, Option<Ran>) {
        let (method, address, wants) = request_of(&args(words)).unwrap();
        let (ours, theirs) = tokio::io::duplex(64);
        let (line, got) = tokio::join!(serve(theirs, status, body), ask(ours, method, &address));
        let (status, body) = got.unwrap();
        (line, read(status, &body, wants))
    }

    #[tokio::test]
    async fn an_answer_reads_as_the_cli_would_print_it() {
        let image = r#"{"Id":"sha256:1","Config":{"Labels":{"a":"b"}}}"#;
        let (line, ran) = asked(&["image", "inspect", "andaime/sandbox:1"], "200 OK", image).await;
        assert_eq!(line, "GET /images/andaime/sandbox:1/json HTTP/1.1");
        assert_eq!(parse_first(&ran.unwrap().stdout), serde_json::from_str(image).unwrap());

        let (line, ran) = asked(&["container", "inspect", "andaime-w-a"], "200 OK", r#"{"State":{}}"#).await;
        assert_eq!(line, "GET /containers/andaime-w-a/json HTTP/1.1");
        assert!(ran.unwrap().ok());

        for command in ["pause", "unpause"] {
            let (line, ran) = asked(&[command, "andaime-w-a"], "204 No Content", "").await;
            assert_eq!(line, format!("POST /containers/andaime-w-a/{command} HTTP/1.1"));
            assert!(ran.is_some_and(|ran| ran.ok() && ran.stdout.is_empty()));
        }
    }

    #[tokio::test]
    async fn the_list_of_processes_is_as_strict_as_the_clis() {
        let top = top_args("andaime-w-a");
        let top: Vec<&str> = top.iter().map(String::as_str).collect();
        let list = |rows: &str| format!(r#"{{"Titles":["PID","UID","NLWP","STAT"],"Processes":[{rows}]}}"#);
        let own = format!(r#"["10","{}","1","Ss"]"#, crate::sandbox::INIT_UID);
        let (line, ran) = asked(&top, "200 OK", &list(&own)).await;
        assert_eq!(line, "GET /containers/andaime-w-a/top?ps_args=-e%20-o%20pid,uid,nlwp,stat HTTP/1.1");
        assert_eq!(agents_processes(&ran.unwrap().stdout).unwrap(), None);

        let (_, ran) = asked(&top, "200 OK", &list(&format!(r#"{own},["11","1000","1","S"]"#))).await;
        assert_eq!(agents_processes(&ran.unwrap().stdout).unwrap().as_deref(), Some("pid 11 uid 1000 S"));
        let (_, ran) = asked(&top, "200 OK", &list(&format!(r#"{own},["11","1000 1","S"]"#))).await;
        assert!(agents_processes(&ran.unwrap().stdout).is_ok_and(|left| left.is_some()), "never taken for clean");
        for odd in [list(&format!("{own},[11]")), list("7"), "{}".to_owned(), "nonsense".to_owned()] {
            assert!(asked(&top, "200 OK", &odd).await.1.is_none(), "{odd}");
        }
    }

    #[tokio::test]
    async fn what_is_no_plain_yes_is_left_to_the_cli() {
        let gone = r#"{"message":"No such container: andaime-w-a"}"#;
        assert!(asked(&["container", "inspect", "andaime-w-a"], "404 Not Found", gone).await.1.is_none());
        assert!(asked(&["pause", "andaime-w-a"], "409 Conflict", gone).await.1.is_none());
        assert!(asked(&["pause", "andaime-w-a"], "200 OK", "{}").await.1.is_none());
        let others: [&[&str]; 6] = [
            &["run", "--detach", "x"],
            &["rm", "--force", "x"],
            &["image", "inspect", "a", "b"],
            &["container", "inspect", "../images/x"],
            &["container", "inspect", "a?all=1"],
            &["top", "x", "-o", "pid&x=1"],
        ];
        for other in others {
            assert!(request_of(&args(other)).is_none(), "{other:?}");
        }
        assert!(answer(Path::new("/nonexistent/docker.sock"), &args(&["pause", "a"])).await.is_none());
    }

    #[test]
    fn only_the_socket_the_cli_would_use_is_asked() {
        let home = tempfile::tempdir().unwrap();
        let with = |vars: &[(&str, &str)]| {
            let home = ("HOME", home.path().to_str().unwrap());
            let vars: Vec<(&str, &str)> = vars.iter().copied().chain([home]).collect();
            socket(|name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| OsString::from(v)))
        };
        assert_eq!(with(&[]), Some(PathBuf::from(SOCKET)));
        assert_eq!(with(&[("DOCKER_HOST", "unix:///run/user/1/docker.sock")]), Some("/run/user/1/docker.sock".into()));
        assert_eq!(with(&[("DOCKER_HOST", "tcp://10.0.0.1:2376")]), None);
        assert_eq!(with(&[("DOCKER_CONTEXT", "far")]), None);
        std::fs::create_dir(home.path().join(".docker")).unwrap();
        std::fs::write(home.path().join(".docker/config.json"), r#"{"auths":{}}"#).unwrap();
        assert_eq!(with(&[]), Some(PathBuf::from(SOCKET)));
        std::fs::write(home.path().join(".docker/config.json"), r#"{"currentContext":"rootless"}"#).unwrap();
        assert_eq!(with(&[]), None, "the CLI goes elsewhere");
    }

    /// Without any `docker` command: the socket alone answers.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_call_needs_no_docker_process_where_the_socket_answers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let docker = crate::docker::Docker { bin: dir.path().join("no-docker"), socket: Some(path) };
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in [("200 OK", r#"{"Id":"x"}"#), ("204 No Content", ""), ("500 Internal", "{}")] {
                seen.push(serve(listener.accept().await.unwrap().0, status, body).await);
            }
            seen
        });
        docker.run_ok("inspect", &args(&["container", "inspect", "a"])).await.unwrap();
        docker.run_ok("pause", &args(&["pause", "a"])).await.unwrap();
        let failed = docker.run_ok("unpause", &args(&["unpause", "a"])).await.unwrap_err();
        assert!(failed.to_string().contains("no-docker"), "then the CLI is asked: {failed}");
        assert_eq!(server.await.unwrap().len(), 3);
    }
}
