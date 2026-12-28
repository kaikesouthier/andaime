//! What an answer is: a web page or something else, and the page that was asked for or a sign-in in its place.

use super::kept::Said;
use url::Url;

/// What a web page says it is.
const WEB: [&str; 3] = ["text/html", "text/plain", "application/xhtml+xml"];
/// The words of an address that is there to sign in, as a part of its path or the first of its host.
const SIGN_IN: [&str; 18] = [
    "login",
    "log-in",
    "log_in",
    "logon",
    "signin",
    "sign-in",
    "sign_in",
    "sso",
    "auth",
    "authenticate",
    "authorize",
    "oauth",
    "oauth2",
    "saml",
    "saml2",
    "anmelden",
    "anmeldung",
    "connexion",
];
/// How the title of a page that asks to sign in begins or ends.
const SIGN_IN_TITLES: [&str; 12] = [
    "log in",
    "login",
    "log on",
    "logon",
    "sign in",
    "sign-in",
    "anmelden",
    "anmeldung",
    "connexion",
    "iniciar sesión",
    "登录",
    "ログイン",
];

/// What an answer is instead of a web page, by the type it says it has.
pub(super) fn no_page(content_type: Option<&str>) -> Option<String> {
    let Some(said) = content_type else { return Some("something without a type".to_owned()) };
    let kind = said.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    (!WEB.contains(&kind.as_str())).then(|| format!("`{kind}`"))
}

/// Whether what says it is text is none, by its first bytes: many servers call every file they do not know
/// `text/plain`.
pub(super) fn is_binary(start: &[u8]) -> bool {
    let wide = start.starts_with(&[0xff, 0xfe]) || start.starts_with(&[0xfe, 0xff]);
    !wide && start.iter().take(1024).any(|b| *b == 0)
}

/// The title of the page that begins with `html`.
pub(super) fn title(html: &str) -> &str {
    let lower = html.to_ascii_lowercase();
    let inner = || {
        let open = lower.find("<title")?;
        let from = open + lower.get(open..)?.find('>')? + 1;
        let to = from + lower.get(from..)?.find("</title")?;
        // Lower case has the same length, as only ASCII letters are changed.
        html.get(from..to)
    };
    inner().unwrap_or_default().trim()
}

/// Whether `url` is there to sign in.
fn signs_in(url: &Url) -> bool {
    let word = |w: &str| {
        let w = w.split('.').next().unwrap_or_default().to_ascii_lowercase();
        SIGN_IN.contains(&w.as_str())
    };
    url.host_str().is_some_and(word) || url.path_segments().is_some_and(|mut parts| parts.any(word))
}

/// How the site asks to sign in for the page at `url`, if it does. `start` is how its answer begins.
pub(super) fn sign_in(url: &Url, said: &Said, start: &str) -> Option<String> {
    if matches!(said.status, 401 | 407) {
        return Some(format!("it answered {} (sign in first)", said.status));
    }
    if signs_in(url) {
        return None;
    }
    if let Some(to) = said.location.as_deref().filter(|_| (300..400).contains(&said.status)) {
        let leads = Url::parse(to).is_ok_and(|to| signs_in(&to));
        return leads.then(|| format!("it leads to a sign-in page ({to})"));
    }
    let lower = start.to_ascii_lowercase();
    let asks = ["type=\"password\"", "type='password'", "type=password"].iter().any(|field| lower.contains(field));
    let title = title(&lower);
    let named = SIGN_IN_TITLES.iter().any(|t| title.starts_with(t) || title.ends_with(t));
    (asks && named).then(|| "it shows a sign-in page in place of the page".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(status: u16, location: Option<&str>) -> Said {
        Said {
            url: String::new(),
            status,
            location: location.map(str::to_owned),
            content_type: None,
            dropped: None,
            at: 0,
        }
    }

    #[test]
    fn only_html_and_plain_text_are_web_pages() {
        for page in ["text/html", "Text/HTML; charset=utf-8", "text/plain;charset=x", "application/xhtml+xml"] {
            assert_eq!(no_page(Some(page)), None, "{page}");
        }
        for (kind, is) in [
            (Some("application/pdf"), "`application/pdf`"),
            (Some("application/octet-stream; x=y"), "`application/octet-stream`"),
            (Some("text/xml"), "`text/xml`"),
            (Some(""), "``"),
            (None, "something without a type"),
        ] {
            assert_eq!(no_page(kind).as_deref(), Some(is));
        }
        assert!(is_binary(b"\x27\x05\x19\x56\0\0") && is_binary(b"PK\x03\x04\x14\0"));
        assert!(!is_binary(b"plain words") && !is_binary("größer".as_bytes()) && !is_binary(b"\xff\xfeh\0i\0"));
    }

    #[test]
    fn a_sign_in_in_place_of_the_page() {
        let url = |u: &str| Url::parse(u).unwrap();
        let page = url("https://a.org/products/x");
        let form = "<html><head><TITLE lang=en> Log in | Maker </TITLE></head><input name=p type=\"password\">";
        for (said, start) in [
            (said(401, None), ""),
            (said(302, Some("https://a.org/en/Login.aspx?back=%2Fproducts")), ""),
            (said(302, Some("https://sso.a.org/start")), ""),
            (said(200, None), form),
            (said(200, None), "<title>Maker - Sign In</title><input type='password'>"),
        ] {
            assert!(sign_in(&page, &said, start).is_some(), "{said:?} {start}");
        }
        for (said, start) in [
            (said(302, Some("https://a.org/products/x/")), ""),
            (said(301, Some("https://a.org/blog/login-problems")), ""),
            // A page with a small form to sign in at its top is still the page.
            (said(200, None), "<title>Routers | Maker</title><input type=password>"),
            (said(200, None), "<title>Login server SX-10</title>"),
            (said(404, None), ""),
        ] {
            assert_eq!(sign_in(&page, &said, start), None, "{said:?} {start}");
        }
        // Who asks for the sign-in page gets it: nothing stands in the place of anything.
        assert_eq!(sign_in(&url("https://a.org/login"), &said(200, None), form), None);
    }

    #[test]
    fn the_title_of_a_page() {
        for (html, is) in [
            ("<title>Just a moment...</title>", "Just a moment..."),
            ("<head><Title data-x='1'>\n Größe İ </TITLE>", "Größe İ"),
            ("<title>never ends", ""),
            ("no title", ""),
        ] {
            assert_eq!(title(html), is, "{html}");
        }
    }
}
