//! Andaime's web reading, shared by the worker's `web_fetch` and `browse` tools and the
//! controller's `web_search`:
//!
//! - [`render`] and [`content`]: a page as readable text (HTML through a real HTML5 parser,
//!   JSON pretty printed, text as it is), with its links as absolute URLs, cut to a size.
//! - [`pace`]: one request a second per host, and a cap on requests in flight.
//! - [`block`]: telling a bot check, a refusal or a rate limit from a page. An unsolved check
//!   ends the call with "this site blocks automated access: use another source".
//! - [`urls`]: which URLs may be asked for.
//! - [`cdp`] and [`browse`]: a hand-written DevTools-protocol client (no WebDriver) and the
//!   driver of one page in a real Chromium. The browser is a real one: it only turns off
//!   Chromium's WebDriver automation flag (as Codado does), spoofs no user agent or fingerprint,
//!   and keeps no profile between calls.
//! - [`captcha`] and [`captcha_solver`]: finding captchas on a page, the free checkbox click, the
//!   opt-in paid solving service (2Captcha / CapMonster Cloud, proxyless reCAPTCHA and Turnstile
//!   only, with a daily spend cap) and handing a solved token to the page.
//! - [`search`]: web search over free backends first, merged.
//!
//! `web_fetch` and `web_search` say truthfully what they are and send their own plain names
//! ([`FETCH_AGENT`], [`SEARCH_AGENT`]); `browse` sends Chromium's own user agent.

pub mod block;
pub mod browse;
pub mod captcha;
pub mod captcha_solver;
pub mod cdp;
pub mod content;
mod dom;
pub mod pace;
pub mod render;
pub mod search;
pub mod urls;

/// The `User-Agent` of `web_fetch`: its own name and version, nothing borrowed.
pub const FETCH_AGENT: &str = concat!("andaime-fetch/", env!("CARGO_PKG_VERSION"));
/// The `User-Agent` of `web_search`'s requests to search services.
pub const SEARCH_AGENT: &str = concat!("andaime-search/", env!("CARGO_PKG_VERSION"));
