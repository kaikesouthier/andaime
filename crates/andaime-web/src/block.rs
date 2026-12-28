//! Telling a challenge or a block from a page: a bot check (Cloudflare, Turnstile, hCaptcha,
//! reCAPTCHA, DataDome, PerimeterX, Imperva, Akamai, Sucuri, DDoS-Guard, AWS WAF), a refusal
//! (403) or a rate limit (429).
//!
//! `web_fetch` and `web_search` cannot run JavaScript or captchas: any of these ends the call
//! with "use another source". `browse` first tries a captcha the page carries (`captcha.rs`,
//! free checkbox first, then the owner's opt-in paid solver for reCAPTCHA and Turnstile); only a
//! check that remains unsolved is a block, and then the answer is the same: use another source.

/// Why a response counts as a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// A bot check or an interstitial, by the vendor whose marks it carries.
    Challenge(&'static str),
    /// HTTP 403 without a challenge page.
    Refused,
    /// HTTP 429.
    RateLimited,
}

/// What the agent is told: it starts with the fixed sentence the tools' descriptions name.
pub const BLOCKED: &str = "This site blocks automated access: use another source.";

impl Block {
    fn why(&self, status: u16) -> String {
        match self {
            Self::Challenge(vendor) => format!("it answered with a bot check ({vendor}, HTTP {status})"),
            Self::Refused => format!("it refused the request (HTTP {status})"),
            Self::RateLimited => format!("it limits automated requests (HTTP {status})"),
        }
    }

    /// The message for a block of `url` with HTTP `status`.
    #[must_use]
    pub fn message(&self, url: &str, status: u16) -> String {
        let why = self.why(status);
        format!(
            "{BLOCKED} {url}: {why}. Do not retry it, and do not work around it (no other tool, user agent or \
             address): find the information elsewhere."
        )
    }

    /// The message for a block of `url` that carried a captcha which did not pass: `what` says
    /// whether the free attempt or a paid solve may still help, without forbidding either.
    #[must_use]
    pub fn message_captcha(&self, url: &str, status: u16, what: &str) -> String {
        let why = self.why(status);
        format!(
            "{BLOCKED} {url}: {why}. {what} Do not retry the page unchanged, and do not work around the \
             block with another identity or address: find the information elsewhere."
        )
    }

    /// A short name for metadata.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Challenge(_) => "challenge",
            Self::Refused => "refused",
            Self::RateLimited => "rate_limited",
        }
    }
}

/// Marks of bot checks in a page, lowercase, with their vendor.
const MARKS: &[(&str, &str)] = &[
    ("/cdn-cgi/challenge-platform/", "Cloudflare"),
    ("challenges.cloudflare.com", "Cloudflare Turnstile"),
    ("cf-turnstile", "Cloudflare Turnstile"),
    ("_cf_chl_opt", "Cloudflare"),
    ("cf-browser-verification", "Cloudflare"),
    ("cf_chl_", "Cloudflare"),
    ("hcaptcha.com", "hCaptcha"),
    ("h-captcha", "hCaptcha"),
    ("google.com/recaptcha", "reCAPTCHA"),
    ("recaptcha/api.js", "reCAPTCHA"),
    ("g-recaptcha", "reCAPTCHA"),
    ("captcha-delivery.com", "DataDome"),
    ("geo.captcha-delivery", "DataDome"),
    ("px-captcha", "PerimeterX"),
    ("perimeterx", "PerimeterX"),
    ("_incapsula_resource", "Imperva"),
    ("incapsula incident", "Imperva"),
    ("errors.edgesuite.net", "Akamai"),
    ("sucuri website firewall", "Sucuri"),
    ("ddos-guard", "DDoS-Guard"),
    ("awswaf", "AWS WAF"),
    ("aws-waf-token", "AWS WAF"),
];

/// Titles of interstitial pages, lowercase: a page with one of these and a mark is a check
/// whatever its status.
const TITLES: &[&str] = &[
    "just a moment",
    "attention required",
    "checking your browser",
    "please wait",
    "verify you are human",
    "are you a robot",
    "access denied",
    "security check",
    "one more step",
    "ddos-guard",
    "human verification",
    "captcha",
    "bot verification",
];

/// Whether a response is a block. `headers` are (name, value) pairs, any case; `body` is (the
/// start of) the page as text; `title` its title, if it has one.
#[must_use]
pub fn detect(status: u16, headers: &[(String, String)], body: &str, title: &str) -> Option<Block> {
    let header = |name: &str| headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    if header("cf-mitigated").is_some_and(|v| v.trim().eq_ignore_ascii_case("challenge")) {
        return Some(Block::Challenge("Cloudflare"));
    }
    let head = body.get(..body.len().min(256 * 1024)).unwrap_or(body);
    let lower = head.to_ascii_lowercase();
    let mark = MARKS.iter().find(|(m, _)| lower.contains(m)).map(|(_, vendor)| *vendor);
    let title = title.trim().to_ascii_lowercase();
    let interstitial = TITLES.iter().any(|t| title.starts_with(t));
    match (status, mark) {
        (403 | 429 | 503, Some(vendor)) => Some(Block::Challenge(vendor)),
        (_, Some(vendor)) if interstitial => Some(Block::Challenge(vendor)),
        (403, None) => Some(Block::Refused),
        (429, None) => Some(Block::RateLimited),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none() -> Vec<(String, String)> {
        Vec::new()
    }

    #[test]
    fn a_cloudflare_challenge_page_is_a_block() {
        let page = include_str!("../tests/fixtures/cloudflare-challenge.html");
        assert_eq!(detect(403, &none(), page, "Just a moment..."), Some(Block::Challenge("Cloudflare")));
        // The header alone says so.
        let headers = vec![("CF-Mitigated".to_owned(), "challenge".to_owned())];
        assert_eq!(detect(200, &headers, "", ""), Some(Block::Challenge("Cloudflare")));
        // A check served with 200 is still one, by its title and its marks.
        assert_eq!(detect(200, &none(), page, "Just a moment..."), Some(Block::Challenge("Cloudflare")));
    }

    #[test]
    fn a_plain_403_and_a_429_are_blocks() {
        let page = include_str!("../tests/fixtures/plain-403.html");
        assert_eq!(detect(403, &none(), page, "403 Forbidden"), Some(Block::Refused));
        let page = include_str!("../tests/fixtures/rate-limited-429.html");
        assert_eq!(detect(429, &none(), page, "Too Many Requests"), Some(Block::RateLimited));
        let message = Block::RateLimited.message("https://x.org/a", 429);
        assert!(message.starts_with(BLOCKED), "{message}");
        let message = Block::RateLimited.message_captcha("https://x.org/a", 429, "The captcha did not pass.");
        assert!(message.starts_with(BLOCKED), "{message}");
        assert!(message.contains("HTTP 429") && message.contains("The captcha did not pass."));
    }

    #[test]
    fn a_normal_page_with_a_captcha_form_is_not_a_block() {
        let page = r#"<title>Contact us</title><form><div class="g-recaptcha" data-sitekey="x"></div></form>
            <p>Our support team answers within a day.</p>"#;
        assert_eq!(detect(200, &none(), page, "Contact us"), None);
        assert_eq!(detect(404, &none(), "<p>Not found</p>", "Not found"), None);
        assert_eq!(detect(503, &none(), "<p>Down for maintenance</p>", "Maintenance"), None);
    }

    #[test]
    fn other_vendors_are_named() {
        let page = r#"<html><head><title>Access Denied</title></head><body>Reference #18.abc
            https://errors.edgesuite.net/18.abc</body></html>"#;
        assert_eq!(detect(403, &none(), page, "Access Denied"), Some(Block::Challenge("Akamai")));
        let page = r#"<script src="https://geo.captcha-delivery.com/captcha/"></script>"#;
        assert_eq!(detect(403, &none(), page, ""), Some(Block::Challenge("DataDome")));
    }
}
