//! The head of a request: read from the client, taken apart strictly, and written anew for the host.

use super::refuse::{Refusal, bad, refusal};
use andaime_proto::Host;
use tokio::io::{AsyncRead, AsyncReadExt as _};

/// Fields that concern only one hop, never forwarded.
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authorization",
    "proxy-authenticate",
    "te",
    "trailer",
    "upgrade",
    "host",
];

/// Fields that frame the body, which is passed on as it is: kept even if `Connection` names them.
const FRAMING: [&str; 2] = ["content-length", "transfer-encoding"];

/// Where a request goes.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// `CONNECT host:port`.
    Tunnel { host: Host, port: u16 },
    /// An absolute `http://` URL; `path` is what the request line gets (`/x?y`).
    Http { host: Host, port: u16, path: String },
}

impl Target {
    pub(super) fn host(&self) -> &Host {
        match self {
            Self::Tunnel { host, .. } | Self::Http { host, .. } => host,
        }
    }

    pub(super) fn port(&self) -> u16 {
        match self {
            Self::Tunnel { port, .. } | Self::Http { port, .. } => *port,
        }
    }
}

/// A parsed request head.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Request {
    pub(super) method: String,
    pub(super) target: Target,
    pub(super) headers: Vec<(String, String)>,
}

#[derive(Debug)]
pub(super) enum HeadError {
    /// The client went away (or the read failed) before a whole head came.
    Closed,
    TooLarge,
}

/// Reads up to the end of the head (the empty line). Returns the head, and whatever the client
/// sent after it (the start of a body, or of a TLS handshake).
pub(super) async fn read_head<S: AsyncRead + Unpin>(
    client: &mut S,
    max: usize,
) -> Result<(Vec<u8>, Vec<u8>), HeadError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        let n = client.read(&mut chunk).await.map_err(|_| HeadError::Closed)?;
        if n == 0 {
            return Err(HeadError::Closed);
        }
        let from = buf.len().saturating_sub(3);
        buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
        if let Some(at) = buf.get(from..).and_then(|tail| tail.windows(4).position(|w| w == b"\r\n\r\n")) {
            let end = from + at + 4;
            if end > max {
                return Err(HeadError::TooLarge);
            }
            let rest = buf.split_off(end);
            return Ok((buf, rest));
        }
        if buf.len() > max {
            return Err(HeadError::TooLarge);
        }
    }
}

/// A token, as HTTP names methods and fields.
fn is_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Parses a request head, strictly: CRLF line ends, no folded or malformed fields, at most
/// `max_headers` fields.
pub(super) fn parse(head: &[u8], max_headers: usize) -> Result<Request, Refusal> {
    let text = std::str::from_utf8(head).map_err(|_| bad("the request head is not UTF-8"))?;
    let text = text.strip_suffix("\r\n\r\n").ok_or_else(|| bad("the request head does not end"))?;
    let mut lines = text.split("\r\n");
    let line = lines.next().unwrap_or_default();
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad("a request line is `METHOD target HTTP/1.1`"));
    };
    if !is_token(method) || !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(bad("a request line is `METHOD target HTTP/1.1`"));
    }
    if target.is_empty() || target.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(bad("the request target is malformed"));
    }
    let mut headers = Vec::new();
    for line in lines {
        if headers.len() >= max_headers {
            return Err(refusal(431, format!("the request has more than {max_headers} header fields")));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(bad("a header field is `Name: value`"));
        };
        // A name with spaces around it, or a folded line, is no token.
        if !is_token(name) || line.contains(['\r', '\n']) {
            return Err(bad("a header field is malformed"));
        }
        let value = value.trim_matches([' ', '\t']);
        if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return Err(bad("a header field holds a control character"));
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    let target = if method == "CONNECT" {
        let (host, port) = authority(target, None)?;
        Target::Tunnel { host, port }
    } else {
        absolute(target)?
    };
    Ok(Request { method: method.to_owned(), target, headers })
}

/// An absolute `http://` URL, as a forward proxy gets it.
fn absolute(target: &str) -> Result<Target, Refusal> {
    let Some((scheme, rest)) = target.split_once("://") else {
        return Err(bad("send the whole URL (`http://host/path`) to the proxy, or use CONNECT"));
    };
    if scheme.eq_ignore_ascii_case("https") {
        return Err(bad("HTTPS goes through CONNECT: the proxy does not open TLS itself"));
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return Err(bad(format!("the proxy forwards only http:// URLs and CONNECT, not {scheme}://")));
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (auth, path) = rest.split_at_checked(end).ok_or_else(|| bad("the URL is malformed"))?;
    if path.contains('#') {
        return Err(bad("a URL sent to the proxy has no fragment"));
    }
    let path = match path {
        "" => "/".to_owned(),
        p if p.starts_with('?') => format!("/{p}"),
        p => p.to_owned(),
    };
    let (host, port) = authority(auth, Some(80))?;
    Ok(Target::Http { host, port, path })
}

/// `host:port`, `[v6]:port`, or without the port when there is a default.
fn authority(auth: &str, default_port: Option<u16>) -> Result<(Host, u16), Refusal> {
    if auth.contains('@') {
        return Err(bad("a proxy request names no user"));
    }
    let (host, port) = if let Some(rest) = auth.strip_prefix('[') {
        let (inner, after) = rest.split_once(']').ok_or_else(|| bad("an IPv6 address needs its closing `]`"))?;
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':').ok_or_else(|| bad("a port follows `:`"))?),
        };
        (format!("[{inner}]"), port)
    } else {
        match auth.rsplit_once(':') {
            Some((h, _)) if h.contains(':') => return Err(bad("an IPv6 address goes in brackets")),
            Some((h, p)) => (h.to_owned(), Some(p)),
            None => (auth.to_owned(), None),
        }
    };
    let port = match (port, default_port) {
        (Some(p), _) => {
            let ok = !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit());
            p.parse::<u16>().ok().filter(|&p| ok && p > 0).ok_or_else(|| bad(format!("`{p}` is not a port")))?
        }
        (None, Some(d)) => d,
        (None, None) => return Err(bad("CONNECT needs `host:port`")),
    };
    let host = Host::parse(&host).ok_or_else(|| bad(format!("`{host}` is not a host name or address")))?;
    Ok((host, port))
}

/// The length of a forwarded request's body: its one `Content-Length`, or none. A chunked body
/// is refused: the proxy passes on one request, and must know where it ends.
pub(super) fn body_length(headers: &[(String, String)]) -> Result<u64, Refusal> {
    if headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding")) {
        return Err(refusal(411, "the proxy passes on a request body only with a Content-Length, never chunked"));
    }
    let mut lengths = headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    match (lengths.next(), lengths.next()) {
        (None, _) => Ok(0),
        (Some((_, value)), None) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
            value.parse().map_err(|_| bad("the Content-Length is too large"))
        }
        _ => Err(bad("a request has at most one Content-Length, and it is a number")),
    }
}

/// The head that goes to the host: the path alone, `Host` from the URL, no hop-by-hop fields
/// (nor those `Connection` names), and `Connection: close`.
pub(super) fn forward_head(request: &Request, host: &Host, port: u16, path: &str) -> Vec<u8> {
    let authority = if port == 80 { host.to_string() } else { format!("{host}:{port}") };
    let mut out = format!("{} {path} HTTP/1.1\r\nHost: {authority}\r\n", request.method);
    let named: Vec<String> = request
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("connection") || name.eq_ignore_ascii_case("proxy-connection"))
        .flat_map(|(_, value)| value.split(',').map(|t| t.trim().to_ascii_lowercase()))
        .filter(|t| !FRAMING.contains(&t.as_str()))
        .collect();
    for (name, value) in &request.headers {
        let lower = name.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) || named.contains(&lower) {
            continue;
        }
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    out.into_bytes()
}
