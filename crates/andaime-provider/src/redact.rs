//! Keeping credentials and terminal control characters out of logs, errors and the panel.
//!
//! Three things need care: the API key itself (a [`Secret`] never prints), a URL that may carry
//! credentials (shown only through [`redact_url`]), and text sent by the server (an error body
//! can echo the request's `Authorization` header, or carry escape sequences that act on the
//! terminal of whoever reads the log).

use std::fmt::{self, Write as _};

/// An API key. Its `Debug` output is `Secret(<redacted>)`; the value is reachable only through
/// [`Secret::expose`], so it cannot end up in a log line or an error by accident.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    /// Wraps a key.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The key itself, for the `Authorization` header. Never log or format it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Shortest secret that is masked in server text. A shorter value would also match ordinary
/// words and make the message unreadable; real keys are far longer.
const MIN_MASKED_SECRET: usize = 8;

/// `raw` with everything that may carry a credential removed: user info becomes `***@`, and the
/// query and fragment are cut (`?…`). Scheme, host, port and path stay: they say where a request
/// went. Purely lexical, so it also works on text that is not a valid URL, and it never fails.
pub(crate) fn redact_url(raw: &str) -> String {
    let raw = raw.trim();
    let (base, elided) = match raw.split_once(['?', '#']) {
        Some((base, _)) => (base, true),
        None => (raw, false),
    };
    let (scheme, rest) = match base.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, base),
    };
    let (authority, path) = rest.find('/').and_then(|i| rest.split_at_checked(i)).unwrap_or((rest, ""));
    let (masked, host) = match authority.rsplit_once('@') {
        Some((_, host)) => ("***@", host),
        None => ("", authority),
    };
    let mut out = String::with_capacity(raw.len());
    if let Some(scheme) = scheme {
        out.push_str(scheme);
        out.push_str("://");
    }
    out.push_str(masked);
    out.push_str(host);
    out.push_str(path);
    if elided {
        out.push_str("?…");
    }
    out
}

/// Text received from a server, made safe to log, store and show: the secret is masked, control
/// characters are written as visible escapes (newline and tab stay), and the result is cut to
/// `max_chars` characters.
pub(crate) fn scrub_remote_text(text: &str, secret: Option<&str>, max_chars: usize) -> String {
    let masked;
    let text = match secret.map(str::trim).filter(|s| s.len() >= MIN_MASKED_SECRET) {
        Some(secret) if text.contains(secret) => {
            masked = text.replace(secret, "<redacted>");
            masked.as_str()
        }
        _ => text,
    };
    let mut out = String::with_capacity(text.len().min(max_chars.saturating_mul(4)));
    for (n, c) in text.chars().enumerate() {
        if n >= max_chars {
            out.push('…');
            break;
        }
        if !is_hostile(c) {
            out.push(c);
        } else if u32::from(c) < 0x80 {
            // Writing to a String cannot fail.
            let _ = write!(out, "\\x{:02x}", u32::from(c));
        } else {
            let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
        }
    }
    out
}

/// Control characters (but newline and tab), bidirectional overrides and line separators: they
/// can rewrite what a terminal or a log viewer shows.
fn is_hostile(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\t'))
        || matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        || matches!(c, '\u{2028}' | '\u{2029}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_never_print() {
        let s = Secret::new("sk-live-0123456789");
        assert_eq!(format!("{s:?}"), "Secret(<redacted>)");
        assert_eq!(s.expose(), "sk-live-0123456789");
        assert_eq!(Secret::from("x".to_owned()).expose(), "x");
    }

    #[test]
    fn urls_lose_user_info_query_and_fragment() {
        assert_eq!(redact_url("https://user:pw@host:8443/v1?key=abc#frag"), "https://***@host:8443/v1?…");
        assert_eq!(redact_url("https://tok@gateway.example/v1"), "https://***@gateway.example/v1");
        assert_eq!(redact_url("http://127.0.0.1:11434/v1?token=s3cr3t"), "http://127.0.0.1:11434/v1?…");
        assert_eq!(redact_url("https://host/v1#frag"), "https://host/v1?…");
        assert_eq!(redact_url("https://api.example.com"), "https://api.example.com");
        assert_eq!(redact_url("  http://[::1]:8080/a/b/  "), "http://[::1]:8080/a/b/");
    }

    #[test]
    fn text_that_is_not_a_url_is_redacted_too() {
        let shown = redact_url("user:pass@host/v1?x=1");
        assert!(!shown.contains("pass") && !shown.contains("x=1"), "{shown}");
        assert!(!redact_url("not a url?secret=1").contains("secret"));
        // An `@` in the path is not user info.
        assert_eq!(redact_url("https://host/a@b"), "https://host/a@b");
        assert_eq!(redact_url(""), "");
    }

    #[test]
    fn remote_text_loses_the_secret_and_control_characters() {
        let secret = Some("sk-live-0123456789");
        let out = scrub_remote_text("bad key sk-live-0123456789 \u{1b}[31mred\u{7}\r\nnext\tline\u{9b}", secret, 500);
        assert_eq!(out, "bad key <redacted> \\x1b[31mred\\x07\\x0d\nnext\tline\\u{9b}");
        assert_eq!(scrub_remote_text("plain: é 日本 ✓", secret, 500), "plain: é 日本 ✓");
        assert_eq!(scrub_remote_text("a\u{202e}b", None, 500), "a\\u{202e}b");
        // Short "secrets" would mask ordinary words: they are left alone.
        assert_eq!(scrub_remote_text("a key", Some("key"), 500), "a key");
    }

    #[test]
    fn remote_text_is_cut_after_masking() {
        let secret = "sk-live-0123456789";
        let text = format!("{}{secret}", "x".repeat(5));
        // The cut falls inside where the key was: no part of it survives.
        let out = scrub_remote_text(&text, Some(secret), 10);
        assert_eq!(out, "xxxxx<reda…");
        assert!(!out.contains("sk-"));
        assert_eq!(scrub_remote_text("ééé", None, 2), "éé…");
    }
}
