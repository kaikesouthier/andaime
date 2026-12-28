//! `web_fetch`'s requests go through curl, where the agent's commands run (its container, with
//! its network and egress proxy): the arguments, and reading what curl reports.
//!
//! curl names itself [`andaime_web::FETCH_AGENT`], sends no cookies and no credentials (none are
//! given to it, and `-q` keeps it from reading a `.curlrc`), speaks only http and https, and
//! follows no redirects itself: the tool checks each hop.
//!
//! The response's status line and headers come from curl's standard output (`--include`), never
//! from a marker the origin could forge or oversized headers could push out of a capped stream.
//! curl's standard error only carries its own error message and a tiny status line tagged with a
//! per-call nonce (which the origin never sees), so the origin cannot choose the parsed status or
//! proxy-connect code.

use std::time::Duration;
use url::Url;

/// The most a response may weigh.
pub(crate) const MAX_BODY: usize = 5 * 1024 * 1024;
/// The most response headers kept; more is refused as too large.
const MAX_HEAD: usize = 256 * 1024;
/// How long one request may take.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(20);
/// How long connecting may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// What `web_fetch` accepts.
const ACCEPT: &str = "text/html,application/xhtml+xml,application/json;q=0.9,text/plain;q=0.8,*/*;q=0.5";

/// A fresh per-call nonce for the status line on curl's standard error.
pub(crate) fn nonce() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut hash = std::collections::hash_map::RandomState::new().build_hasher();
    hash.write_u64(NEXT.fetch_add(1, Ordering::Relaxed));
    hash.write_u32(std::process::id());
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    hash.write_u128(nanos);
    let first = hash.finish();
    let mut hash = std::collections::hash_map::RandomState::new().build_hasher();
    hash.write_u64(first);
    hash.write_u32(std::process::id());
    let second = hash.finish();
    format!("{first:016x}{second:016x}")
}

/// The marker prefix on curl's standard error for `nonce`.
fn marker(nonce: &str) -> String {
    format!("@andaime-{nonce} ")
}

/// The arguments of a GET of `url`. The request follows no redirect: the tool checks each hop.
pub(crate) fn argv(url: &Url, timeout: Duration, nonce: &str) -> Vec<String> {
    let write_out = format!("%{{stderr}}\n{}%{{http_code}} %{{http_connect}}\n", marker(nonce));
    let mut args: Vec<String> = [
        "curl",
        // Before anything else: read no configuration file.
        "-q",
        "--silent",
        "--show-error",
        "--globoff",
        "--proto",
        "=http,https",
        "--max-time",
        &timeout.as_secs().max(1).to_string(),
        "--connect-timeout",
        &CONNECT_TIMEOUT.min(timeout).as_secs().max(1).to_string(),
        "--max-filesize",
        &MAX_BODY.to_string(),
        "--compressed",
        "--user-agent",
        andaime_web::FETCH_AGENT,
        "--header",
        &format!("Accept: {ACCEPT}"),
        // The status line and headers are part of the body stream; the worker parses them.
        "--include",
        // Behind a proxy its own "200 Connection established" would come first, and be taken for the page's.
        "--suppress-connect-headers",
        "--output",
        "-",
        "--max-redirs",
        "0",
        "--write-out",
        &write_out,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    args.extend(["--url".to_owned(), url.to_string()]);
    args
}

/// What curl said about a transfer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// The response's status; 0 when there was none.
    pub(crate) status: u16,
    /// The status of a proxy's answer to `CONNECT`; 0 when none was asked.
    pub(crate) connect: u16,
    /// The response's headers, names lowercase, in order.
    pub(crate) headers: Vec<(String, String)>,
    /// curl's own error message, if it wrote one.
    pub(crate) message: String,
}

impl Report {
    /// The first value of the header `name` (lowercase).
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// Reads curl's output: the response head from `stdout` (`--include`), and its status line and
/// error message from `stderr` (tagged with `nonce`). Returns the report and the response body.
pub(crate) fn parse<'a>(stderr: &str, nonce: &str, stdout: &'a [u8]) -> (Report, &'a [u8]) {
    let mark = marker(nonce);
    let mut report = Report::default();
    let mut message = Vec::new();
    for line in stderr.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = bare.strip_prefix(&mark) {
            let mut words = rest.split(' ');
            report.status = words.next().and_then(valid_code).unwrap_or(0);
            report.connect = words.next().and_then(valid_code).unwrap_or(0);
        } else {
            message.push(line);
        }
    }
    report.message = message.concat().trim().to_owned();
    let (status, headers, body) = split_response(stdout);
    if let Some(status) = status {
        report.status = status;
    }
    report.headers = headers;
    (report, body)
}

/// A status code written by curl (`000` when there was none), bounded to what HTTP allows.
fn valid_code(word: &str) -> Option<u16> {
    let code: u16 = word.parse().ok()?;
    (code <= 999).then_some(code)
}

/// Splits `--include` output into the final non-interim status, its headers and the body.
fn split_response(bytes: &[u8]) -> (Option<u16>, Vec<(String, String)>, &[u8]) {
    let mut rest = bytes;
    loop {
        let Some((head, body)) = head_block(rest) else {
            return (None, Vec::new(), bytes);
        };
        let text = String::from_utf8_lossy(head);
        let mut lines = text.split('\n').map(|l| l.trim_end_matches('\r'));
        let Some(first) = lines.next() else { return (None, Vec::new(), bytes) };
        let mut words = first.split_whitespace();
        let version = words.next().unwrap_or_default();
        let status = words.next().and_then(valid_code);
        let (Some(status), true) = (status, version.starts_with("HTTP/")) else {
            return (None, Vec::new(), bytes);
        };
        if (100..200).contains(&status) {
            rest = body;
            continue;
        }
        let mut headers: Vec<(String, String)> = Vec::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            if line.starts_with([' ', '\t'])
                && let Some((_, value)) = headers.last_mut()
            {
                value.push(' ');
                value.push_str(line.trim());
                continue;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
            }
        }
        return (Some(status), headers, body);
    }
}

/// The bytes before the blank line ending a response's head, and the body after it.
fn head_block(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let crlf = bytes.windows(4).position(|w| w == b"\r\n\r\n").map(|at| (at, 4));
    let lf = bytes.windows(2).position(|w| w == b"\n\n").map(|at| (at, 2));
    let (at, len) = match (crlf, lf) {
        (Some(a), Some(b)) => {
            if a.0 <= b.0 {
                a
            } else {
                b
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let split = at + len;
    Some((bytes.get(..at)?, bytes.get(split..)?))
}

/// How much of curl's standard output is read: the body plus room for response headers.
pub(crate) const MAX_READ: usize = MAX_BODY + MAX_HEAD;

/// Why a transfer failed, from curl's exit code, for the model; `None` for success.
pub(crate) fn failure(code: Option<i32>, report: &Report, url: &Url, timeout: Duration) -> Option<Failure> {
    let host = url.host_str().unwrap_or_default();
    let Some(code) = code else { return Some(Failure::Other("curl was stopped by a signal".to_owned())) };
    let f = match code {
        0 => return None,
        56 | 7 if report.connect == 403 => Failure::Egress(host.to_owned()),
        6 => Failure::Unreachable(format!("the name {host} could not be resolved")),
        7 => Failure::Unreachable(format!("{host} could not be reached")),
        28 => Failure::Unreachable(format!("{host} did not answer within {} s", timeout.as_secs().max(1))),
        35 | 51 | 53 | 54 | 58 | 59 | 60 | 66 | 77 | 80 | 82 | 83 | 90 | 91 => {
            Failure::Unreachable(format!("the secure connection to {host} failed (TLS: {})", short(&report.message)))
        }
        52 => Failure::Unreachable(format!("{host} closed the connection without answering")),
        55 | 56 => Failure::Unreachable(format!("the connection to {host} broke off")),
        63 => Failure::TooLarge,
        127 => Failure::NoCurl,
        n => Failure::Other(format!("curl failed with exit code {n}: {}", short(&report.message))),
    };
    Some(f)
}

/// The first 200 characters of curl's message.
pub(crate) fn short(message: &str) -> String {
    let m: String = message.trim().chars().take(200).collect();
    if m.is_empty() { "no detail".to_owned() } else { m }
}

/// Why a transfer gave no response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The agent's network profile does not allow the host.
    Egress(String),
    Unreachable(String),
    TooLarge,
    NoCurl,
    Other(String),
}

impl Failure {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Egress(host) => format!(
                "the network profile of this agent's cluster does not allow {host}; ask for it to be added to the \
                 profile's allowlist, or use another source"
            ),
            Self::Unreachable(why) | Self::Other(why) => why.clone(),
            Self::TooLarge => format!("the response is larger than {} MB, more than web_fetch reads", MAX_BODY >> 20),
            Self::NoCurl => "curl is not installed where this agent's commands run".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_name_the_tool_and_follow_nothing() {
        let url = Url::parse("https://example.org/a b?q=[1]").unwrap();
        let n = nonce();
        let args = argv(&url, TIMEOUT, &n);
        assert_eq!(args[..2], ["curl", "-q"]);
        let after = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].as_str());
        assert_eq!(after("--user-agent"), Some(andaime_web::FETCH_AGENT));
        assert!(andaime_web::FETCH_AGENT.starts_with("andaime-fetch/"));
        assert_eq!(after("--max-redirs"), Some("0"));
        assert_eq!(after("--proto"), Some("=http,https"));
        assert_eq!(after("--url"), Some("https://example.org/a%20b?q=[1]"));
        assert_eq!(after("--output"), Some("-"), "headers come with the body stream");
        assert_eq!(after("--include"), Some("--suppress-connect-headers"), "and only those of the page");
        assert!(!args.iter().any(|a| a == "--location" || a.starts_with("--cookie") || a == "-b" || a == "-u"));
        assert!(after("--write-out").is_some_and(|w| w.contains(&n) && !w.contains("header_json")));
    }

    #[test]
    fn a_fresh_nonce_is_never_repeated() {
        assert_ne!(nonce(), nonce());
        assert_eq!(nonce().len(), 32);
    }

    #[test]
    fn the_report_is_read_from_the_body_stream_and_the_nonce_line() {
        let n = nonce();
        let stderr = format!("curl: (7) Failed to connect\n\n{}301 000\n", marker(&n));
        let stdout = b"HTTP/1.1 301 Moved\r\nContent-Type: text/html\r\nLocation: /b\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\n\r\n<body>";
        let (r, body) = parse(&stderr, &n, stdout);
        assert_eq!((r.status, r.connect), (301, 0));
        assert_eq!(r.header("location"), Some("/b"));
        assert_eq!(r.headers.iter().filter(|(n, _)| n == "set-cookie").count(), 2);
        assert_eq!(r.message, "curl: (7) Failed to connect");
        assert_eq!(body, b"<body>");
    }

    #[test]
    fn a_forged_marker_in_headers_or_without_the_nonce_cannot_set_the_report() {
        let n = nonce();
        // A response header value that looks like the old marker (or even tries the new one
        // without knowing the nonce) changes neither the status nor the header parsing.
        let stdout = b"HTTP/1.1 403 Forbidden\r\nX-Evil: @andaime 200 000\r\nX-Evil2: @andaime-deadbeef 200 000\r\nContent-Type: text/plain\r\n\r\nbody";
        let stderr = format!("curl: (22) error\n@andaime 500 000\n{}403 000\n", marker(&n));
        let (r, body) = parse(&stderr, &n, stdout);
        assert_eq!((r.status, r.connect), (403, 0));
        assert_eq!(r.headers.iter().filter(|(name, _)| name == "x-evil" || name == "x-evil2").count(), 2);
        assert_eq!(body, b"body");
    }

    #[test]
    fn huge_headers_do_not_truncate_the_report() {
        let n = nonce();
        let big = "a".repeat(200 * 1024);
        let mut stdout = format!("HTTP/1.1 200 OK\r\nX-Big: {big}\r\nContent-Type: text/plain\r\n\r\n").into_bytes();
        stdout.extend_from_slice(b"hello");
        let stderr = format!("{}200 000\n", marker(&n));
        let (r, body) = parse(&stderr, &n, &stdout);
        assert_eq!(r.status, 200);
        assert_eq!(r.header("x-big").map(str::len), Some(200 * 1024));
        assert_eq!(r.header("content-type"), Some("text/plain"));
        assert_eq!(body, b"hello");
    }

    #[test]
    fn interim_responses_and_errors_parse_cleanly() {
        let n = nonce();
        let stdout = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/2 204\r\nX: 1\r\n\r\n";
        let (r, body) = parse(&format!("{}204 000\n", marker(&n)), &n, stdout);
        assert_eq!(r.status, 204);
        assert_eq!(r.header("x"), Some("1"));
        assert!(body.is_empty());
        // No output at all: status 0, curl's message kept.
        let (r, body) = parse("curl: (7) Failed to connect to 127.0.0.1 port 9: Connection refused\n", &n, b"");
        assert_eq!(r.status, 0);
        assert_eq!(r.connect, 0);
        assert!(r.message.starts_with("curl: (7) Failed to connect"), "{}", r.message);
        assert!(body.is_empty());
        // A status outside HTTP's range is clamped to 0.
        let (r, _) = parse(&format!("{}99999 000\n", marker(&n)), &n, b"");
        assert_eq!((r.status, r.connect), (0, 0));
    }

    #[test]
    fn exit_codes_become_messages() {
        let url = Url::parse("https://example.org/").unwrap();
        let none = Report::default();
        assert_eq!(failure(Some(0), &none, &url, TIMEOUT), None);
        let blocked = Report { connect: 403, ..Report::default() };
        assert_eq!(failure(Some(56), &blocked, &url, TIMEOUT), Some(Failure::Egress("example.org".into())));
        assert!(failure(Some(56), &blocked, &url, TIMEOUT).unwrap().message().contains("network profile"));
        assert!(failure(Some(28), &none, &url, TIMEOUT).unwrap().message().contains("did not answer within 20 s"));
        assert_eq!(failure(Some(63), &none, &url, TIMEOUT), Some(Failure::TooLarge));
        assert!(matches!(failure(Some(2), &none, &url, TIMEOUT), Some(Failure::Other(_))));
        assert!(matches!(failure(None, &none, &url, TIMEOUT), Some(Failure::Other(_))), "killed is not a success");
    }
}
