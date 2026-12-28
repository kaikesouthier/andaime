//! What may be asked of a service: the path of a request in one form only, and the rules it is
//! held against. What is checked is what is sent.

use axum::http::Method;
use std::fmt;

/// A rule's text, `METHOD /path`, and what it matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Rule {
    /// `None` for `*`: any method.
    method: Option<Method>,
    segments: Vec<Segment>,
    text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Segment {
    Is(String),
    /// `*`: any one segment that is not empty.
    Any,
    /// `**`: whatever is left, also nothing.
    Rest,
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Rule {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut words = text.split_whitespace();
        let (Some(method), Some(path), None) = (words.next(), words.next(), words.next()) else {
            return Err(format!("`{text}` must be a method and a path, such as `GET /v1/**`"));
        };
        let method = match method {
            "*" => None,
            m if m.bytes().all(|b| b.is_ascii_uppercase()) => {
                let method = Method::from_bytes(m.as_bytes()).map_err(|_| format!("`{m}` is not a method"))?;
                if never(&method) {
                    return Err(format!("{m} is never passed on"));
                }
                Some(method)
            }
            m => return Err(format!("`{m}` must be a method in capitals, or `*` for any")),
        };
        let Some(path_segments) = path.strip_prefix('/') else {
            return Err(format!("the path `{path}` must begin with /"));
        };
        if path.contains(['?', '#', '%', '\\', ';']) {
            return Err(format!("the path `{path}` must be plain: no ?, #, %, ; or \\"));
        }
        let words: Vec<&str> = path_segments.split('/').collect();
        let last = words.len().saturating_sub(1);
        let mut segments = Vec::with_capacity(words.len());
        for (i, word) in words.into_iter().enumerate() {
            segments.push(match word {
                "*" => Segment::Any,
                "**" if i == last => Segment::Rest,
                "**" => return Err(format!("in `{path}`, ** stands for the rest: it must come last")),
                w if w.contains('*') => {
                    return Err(format!("in `{path}`, * stands for a whole segment, not for a part of one"));
                }
                "." | ".." => return Err(format!("the path `{path}` must have no . or .. in it")),
                "" if i < last => return Err(format!("the path `{path}` has an empty segment")),
                w => Segment::Is(w.to_owned()),
            });
        }
        Ok(Self { method, segments, text: format!("{} {path}", method_text(text)) })
    }

    pub(super) fn allows(&self, method: &Method, path: &Path) -> bool {
        !never(method)
            && self.method.as_ref().is_none_or(|m| m == method)
            && matches(&self.segments, &path.segments)
            && path.split.as_ref().is_none_or(|split| matches(&self.segments, split))
    }
}

fn method_text(rule: &str) -> &str {
    rule.split_whitespace().next().unwrap_or_default()
}

/// CONNECT asks for a tunnel, and TRACE to be sent back what was received: the key too.
fn never(method: &Method) -> bool {
    matches!(*method, Method::CONNECT | Method::TRACE)
}

fn matches(rule: &[Segment], path: &[String]) -> bool {
    match (rule.split_first(), path.split_first()) {
        (Some((Segment::Rest, _)), _) | (None, None) => true,
        (Some((Segment::Any, rule)), Some((word, path))) => !word.is_empty() && matches(rule, path),
        (Some((Segment::Is(is), rule)), Some((word, path))) => is == word && matches(rule, path),
        _ => false,
    }
}

/// The path of a request below its service's address, in the one form it is checked and sent in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Path {
    /// Decoded, for the rules.
    segments: Vec<String>,
    /// The same with each encoded `/` taken for a separator, where there is one: a service may read
    /// it either way (Proxmox takes `local:iso%2Fa.iso` for the name of a volume), so a rule has to
    /// allow both.
    split: Option<Vec<String>>,
    /// As it is sent: encoded only where it must be.
    sent: String,
}

impl Path {
    /// Reads the path of a request, as it arrived.
    ///
    /// # Errors
    /// It could mean another path to the service than to the rules: it goes up or stays (`..`,
    /// `.`), hides a `\` or an encoding in an encoding, or has empty parts.
    pub(super) fn parse(raw: &str) -> Result<Self, &'static str> {
        let rest = match raw.strip_prefix('/') {
            Some(rest) => rest,
            None if raw.is_empty() => "",
            None => return Err("the path must begin with /"),
        };
        let words: Vec<&str> = rest.split('/').collect();
        let last = words.len().saturating_sub(1);
        let mut path =
            Self { segments: Vec::with_capacity(words.len()), split: None, sent: String::with_capacity(raw.len() + 1) };
        for (i, word) in words.into_iter().enumerate() {
            if word.is_empty() && i < last {
                return Err("the path has an empty segment (//)");
            }
            path.sent.push('/');
            let segment = segment(word, &mut path.sent)?;
            for part in segment.split('/') {
                // Some servers cut `;…` off a segment before they look at it.
                if matches!(part.split(';').next(), Some("." | "..")) {
                    return Err("the path must not go up or stay (.. or .)");
                }
                if part.is_empty() && segment.contains('/') {
                    return Err("the path has an empty segment (an encoded / beside another or at an end)");
                }
            }
            path.segments.push(segment);
        }
        if path.segments.iter().any(|s| s.contains('/')) {
            path.split = Some(path.segments.iter().flat_map(|s| s.split('/')).map(str::to_owned).collect());
        }
        Ok(path)
    }

    /// As it goes to the service.
    pub(super) fn sent(&self) -> &str {
        &self.sent
    }
}

/// Decodes one segment, and writes to `sent` how it is sent: a character that needs no encoding
/// loses it, everything else stays as the caller wrote it.
fn segment(word: &str, sent: &mut String) -> Result<String, &'static str> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let encode = |b: u8, sent: &mut String| {
        sent.push('%');
        for half in [b >> 4, b & 15] {
            sent.push(HEX.get(usize::from(half)).copied().unwrap_or(b'0').into());
        }
    };
    let mut decoded = Vec::with_capacity(word.len());
    let mut bytes = word.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' {
            decoded.push(b);
            if unreserved(b) || b"!$&'()*+,;=:@".contains(&b) {
                sent.push(b.into());
            } else {
                encode(b, sent);
            }
            continue;
        }
        let digit = |b: Option<u8>| b.and_then(|b| char::from(b).to_digit(16)).and_then(|d| u8::try_from(d).ok());
        let (Some(high), Some(low)) = (digit(bytes.next()), digit(bytes.next())) else {
            return Err("the path has a % that encodes nothing");
        };
        let b = high * 16 + low;
        decoded.push(b);
        if unreserved(b) {
            sent.push(b.into());
        } else {
            encode(b, sent);
        }
    }
    let decoded = String::from_utf8(decoded).map_err(|_| "the path is not UTF-8")?;
    if decoded.contains('\\') {
        return Err("the path has a \\, which some servers take for a /");
    }
    if decoded.chars().any(char::is_control) {
        return Err("the path has a control character");
    }
    let hex = |b: Option<&u8>| b.is_some_and(u8::is_ascii_hexdigit);
    if decoded.as_bytes().windows(3).any(|w| w.first() == Some(&b'%') && hex(w.get(1)) && hex(w.get(2))) {
        return Err("the path is encoded twice");
    }
    Ok(decoded)
}

/// What means the same encoded or not (RFC 3986).
fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allows(rule: &str, method: &Method, path: &str) -> bool {
        Rule::parse(rule).unwrap().allows(method, &Path::parse(path).unwrap())
    }

    #[test]
    fn a_star_is_one_segment_and_two_are_the_rest() {
        let qemu = "POST /api2/json/nodes/*/qemu";
        assert!(allows(qemu, &Method::POST, "/api2/json/nodes/pve1/qemu"));
        assert!(!allows(qemu, &Method::GET, "/api2/json/nodes/pve1/qemu"), "another method");
        for other in ["/api2/json/nodes/qemu", "/api2/json/nodes/a/b/qemu", "/api2/json/nodes/pve1/qemu/100", "/"] {
            assert!(!allows(qemu, &Method::POST, other), "{other}");
        }
        assert!(!allows(qemu, &Method::POST, "/api2/json/nodes/pve1/qemu/"), "a final / is another path");
        let json = "GET /api2/json/**";
        for path in ["/api2/json", "/api2/json/", "/api2/json/version", "/api2/json/a/b/c"] {
            assert!(allows(json, &Method::GET, path), "{path}");
        }
        assert!(!allows(json, &Method::GET, "/api2/jsonp") && !allows(json, &Method::GET, "/api2"));
        assert!(allows("* /**", &Method::DELETE, "/any") && allows("GET /", &Method::GET, ""));
        assert!(!allows("* /**", &Method::TRACE, "/any") && !allows("* /**", &Method::CONNECT, "/any"));
        assert!(!allows("GET /a/*", &Method::GET, "/a/"), "an empty segment is none");
    }

    #[test]
    fn a_rule_that_could_be_misread_is_refused() {
        for bad in [
            "",
            "GET",
            "/v1",
            "GET v1",
            "get /v1",
            "GET /v1 /v2",
            "GET /a/**/b",
            "GET /vm-*",
            "GET /a//b",
            "GET /../b",
            "GET /a?b=c",
            "GET /a%2fb",
            "TRACE /a",
            "CONNECT /a",
        ] {
            assert!(Rule::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(Rule::parse("  GET   /v1/** ").unwrap().to_string(), "GET /v1/**");
    }

    #[test]
    fn a_path_that_tries_to_escape_is_refused() {
        for bad in [
            "/a/../b",
            "/a/..",
            "/a/./b",
            "/a/%2e%2e/b",
            "/a/.%2E/b",
            "/a/..;x=1/b",
            "/a/%2e%2e%3bx/b",
            "/a%2f..%2fb",
            "/a/..%2Fb",
            "/a%2F%2Fb",
            "/a%2F/b",
            "/%2Fa",
            "/a%5cb",
            "/a\\..\\b",
            "/a//b",
            "//evil.example.com/b",
            "/a/%252e%252e/b",
            "/a%00b",
            "/a%0ab",
            "/a%",
            "/a%zz",
            "/%ff",
            "http://evil.example.com/",
        ] {
            assert!(Path::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_encoded_slash_passes_only_where_it_could_be_either() {
        let volume = "/nodes/pve/storage/local/content/local:iso%2Fa.iso";
        assert_eq!(Path::parse(volume).unwrap().sent(), volume, "it stays encoded");
        assert!(allows("DELETE /nodes/*/storage/*/content/**", &Method::DELETE, volume));
        assert!(!allows("DELETE /nodes/*/storage/*/content/*", &Method::DELETE, volume), "as two segments");
        for hidden in ["/api/v1/count%2Fx", "/api%2Fv1/count", "/api/v1%2fcount", "/api%2Fv1%2Fcount"] {
            assert!(!allows("GET /api/v1/count", &Method::GET, hidden), "{hidden}");
        }
        assert!(
            !allows("GET /vms/*", &Method::GET, "/vms%2F1") && !allows("GET /vms/*", &Method::GET, "/vms/1%2Fstop")
        );
    }

    #[test]
    fn what_is_checked_is_what_is_sent() {
        for (raw, sent) in [
            ("", "/"),
            ("/", "/"),
            ("/nodes/%70ve/qemu", "/nodes/pve/qemu"),
            ("/access/users/root@pam/token/a!b", "/access/users/root@pam/token/a!b"),
            ("/a%3bb;c", "/a%3Bb;c"),
            ("/caf%c3%a9", "/caf%C3%A9"),
            ("/a b\"{}|", "/a%20b%22%7B%7D%7C"),
            ("/...", "/..."),
            ("/100%25", "/100%25"),
        ] {
            assert_eq!(Path::parse(raw).unwrap().sent(), sent, "{raw}");
        }
        assert!(allows("GET /nodes/pve/*", &Method::GET, "/nodes/%70%76e/x"), "an encoded letter is that letter");
        // It reads the same again, so the service cannot see another path.
        let once = Path::parse("/a%3bb/caf%c3%a9").unwrap();
        assert_eq!(Path::parse(once.sent()).unwrap(), once);
    }
}
