//! The web tools: `web_fetch` (one URL, as readable text, through curl) and `browse` (a real
//! Chromium, driven over the DevTools protocol, for pages that need JavaScript). `look` shows the
//! pages an agent is building with the same browser; it reaches no web site, so the rules below
//! are not its own.
//!
//! Both run their programs where the agent's commands run: in its sandbox, so its network
//! profile and the worker's egress proxy apply. Both keep the same rules, in code:
//!
//! - **A truthful identity.** curl names itself `andaime-fetch/<version>` and the search client
//!   `andaime-search/<version>`; the browser is a real Chromium sending its own user agent. Its
//!   launch turns off Chromium's WebDriver automation flag (`AutomationControlled`) and adds no
//!   user-agent override, no fingerprint spoofing and no stealth patch; no cookie, password or
//!   other credential is ever sent.
//! - **Paced**: one request a second per host at most, a few in flight per worker, two browsers
//!   at most.
//! - **Captchas**: `browse` detects a captcha on the page and first tries the free checkbox
//!   click; `{"captcha": "solve"}` asks the owner's opt-in paid solver (2Captcha / CapMonster
//!   Cloud, reCAPTCHA and Turnstile only, with a daily cap) when the worker's environment holds
//!   a key. A challenge that remains unsolved, a refusal (403) or a rate limit (429) ends the
//!   call with "This site blocks automated access: use another source", never a retry or a way
//!   round; `web_fetch` and `web_search` cannot run JavaScript or captchas and always end there.

mod browse;
mod browser;
mod curl;
mod fetch;
mod look;
mod part;
mod proc;

pub(crate) use browse::BrowseTool;
pub(crate) use fetch::WebFetchTool;
pub use fetch::{Fetched, read_page};
pub(crate) use look::LookTool;

use crate::ctx::ToolCtx;
use andaime_web::captcha_solver::Solver;
use andaime_web::pace::{Pacer, Turn};
use andaime_web::urls;
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::{Host, Url};

/// Requests in flight at once, per worker.
const IN_FLIGHT: usize = 4;
/// Browsers running at once, per worker.
const BROWSERS: usize = 2;
/// The longest a call waits for its turn at a host before it gives up.
const MAX_TURN_WAIT: Duration = Duration::from_secs(15);
/// The longest resolving a name may take before the URL is refused.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// How the web tools are set up.
#[derive(Clone, Debug)]
pub struct WebSettings {
    /// Tests only: let the tools reach local and private addresses, such as a test's own
    /// server. Never in production: a URL could then lead into the worker's own network.
    pub allow_private: bool,
    /// How long one request may take.
    pub request_timeout: Duration,
    /// The captcha solver setup: keys from the worker's environment, daily cap and spend file.
    pub solver: Solver,
    /// Try the free captcha click on arrival at a page that greets with a widget.
    pub auto_captcha: bool,
    /// How names are resolved for the address check (the system's resolver in production; tests
    /// give their own, so they need no real DNS).
    pub resolver: Arc<dyn urls::Resolve>,
    /// The worker's own addresses, which a URL may never reach (read from the kernel's tables
    /// when the settings are made).
    pub own_addresses: Arc<HashSet<IpAddr>>,
}

impl Default for WebSettings {
    fn default() -> Self {
        Self {
            allow_private: false,
            request_timeout: curl::TIMEOUT,
            solver: Solver::default(),
            auto_captcha: true,
            resolver: Arc::new(urls::SystemResolver),
            own_addresses: Arc::new(urls::own_addresses()),
        }
    }
}

impl WebSettings {
    /// The settings of a worker whose data directory is `data_dir`: the captcha solver reads
    /// `TWOCAPTCHA_API_KEY` / `CAPMONSTER_API_KEY`, `ANDAIME_CAPTCHA_SERVICE` and
    /// `ANDAIME_CAPTCHA_DAILY_CAP_USD` from the worker's environment, and records the day's
    /// spend in `<data_dir>/web/captcha-spend.json`.
    #[must_use]
    pub fn for_worker(data_dir: &Path) -> Self {
        Self { solver: Solver::from_env(Some(data_dir.join("web").join("captcha-spend.json"))), ..Self::default() }
    }
}

/// What the web tools of one worker share: the pace per host and the browser slots.
pub(crate) struct Web {
    settings: WebSettings,
    pacer: Pacer,
    browsers: Arc<Semaphore>,
}

/// Why a page was not loaded. Each message is for the model.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// The host was asked too often lately.
    Busy(String),
    /// The URL is not one the tools take.
    Url(String),
    /// The request failed.
    Net(curl::Failure),
    /// The program could not run, or what it left could not be cleaned up.
    Host(String),
    Cancelled,
}

impl Stop {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Busy(m) | Self::Url(m) | Self::Host(m) => m.clone(),
            Self::Net(f) => f.message(),
            Self::Cancelled => "the call was cancelled".to_owned(),
        }
    }

    /// A short name for metadata.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Busy(_) => "busy",
            Self::Url(_) => "url",
            Self::Net(curl::Failure::Egress(_)) => "egress",
            Self::Net(_) => "network",
            Self::Host(_) => "host",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A response curl got.
#[derive(Debug)]
pub(crate) struct Got {
    pub(crate) report: curl::Report,
    pub(crate) body: Vec<u8>,
}

impl Web {
    pub(crate) fn new(settings: WebSettings) -> Self {
        Self {
            settings,
            pacer: Pacer::new(andaime_web::pace::PER_HOST, IN_FLIGHT),
            browsers: Arc::new(Semaphore::new(BROWSERS)),
        }
    }

    /// `raw` as a URL the tools take.
    pub(crate) fn url(&self, raw: &str) -> Result<Url, Stop> {
        urls::check(raw, self.settings.allow_private).map_err(|e| Stop::Url(e.to_string()))
    }

    /// Whether `url` may be loaded now: the URL rules, the address check of its host and every
    /// address the host resolves to (every redirect hop comes through here again), then the
    /// host's pace. Returns once the host's turn has come: hold the turn while the request runs,
    /// and drop it before asking for another of the same host.
    pub(crate) async fn admit(&self, url: &Url) -> Result<Turn, Stop> {
        self.check(url).await?;
        self.pace(url, Duration::ZERO).await
    }

    /// Whether a page the browser is showing may request `url` (a sub-frame's document, a script,
    /// an image, an XHR/fetch): the same URL rules and address checks as a page, without its turn
    /// at the host (the pace and the page cap count the main frame's navigations).
    pub(crate) async fn admit_resource(&self, url: &Url) -> Result<(), Stop> {
        self.check(url).await
    }

    /// The URL rules and the address check of its host and every address the host resolves to.
    async fn check(&self, url: &Url) -> Result<(), Stop> {
        let private = self.settings.allow_private;
        urls::check_url(url, private).map_err(|e| Stop::Url(e.to_string()))?;
        if !private {
            let host = urls::host(url);
            let check = |result: Result<(), urls::UrlError>| result.map_err(|e| Stop::Url(e.to_string()));
            match url.host() {
                Some(Host::Ipv4(ip)) => {
                    check(urls::check_own(&host, IpAddr::V4(ip), &self.settings.own_addresses, private))?;
                }
                Some(Host::Ipv6(ip)) => {
                    check(urls::check_own(&host, IpAddr::V6(ip), &self.settings.own_addresses, private))?;
                }
                Some(Host::Domain(_)) => {
                    let Ok(Ok(resolved)) =
                        tokio::time::timeout(RESOLVE_TIMEOUT, self.settings.resolver.resolve(&host)).await
                    else {
                        return Err(Stop::Url(urls::UrlError::Unresolved(host).to_string()));
                    };
                    check(urls::check_resolved(&host, &resolved, &self.settings.own_addresses, private))?;
                }
                None => return Err(Stop::Url(urls::UrlError::NoHost.to_string())),
            }
        }
        Ok(())
    }

    /// Waits for the host's turn, at least `gap` after its last request ended.
    async fn pace(&self, url: &Url, gap: Duration) -> Result<Turn, Stop> {
        self.pacer
            .turn(&urls::host(url), gap, MAX_TURN_WAIT)
            .await
            .map_err(|busy| Stop::Busy(format!("{busy}: try another source first, or this one again later")))
    }

    /// One of the requests allowed in flight at once.
    pub(crate) async fn in_flight(&self) -> Option<OwnedSemaphorePermit> {
        self.pacer.in_flight().await
    }

    /// One of the browsers allowed at once.
    pub(crate) async fn browser(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.browsers).acquire_owned().await.ok()
    }

    /// The captcha solver setup the browser uses.
    pub(crate) fn solver(&self) -> &Solver {
        &self.settings.solver
    }

    /// Whether a page that greets with a captcha widget gets the free attempt on arrival.
    pub(crate) fn auto_captcha(&self) -> bool {
        self.settings.auto_captcha
    }

    /// A GET of `url` through curl, reading at most `max_body` bytes of the response body (more
    /// is [`curl::Failure::TooLarge`]). The request follows no redirect: the caller checks each
    /// hop.
    pub(crate) async fn curl(&self, url: &Url, max_body: usize, ctx: &ToolCtx) -> Result<Got, Stop> {
        let timeout = self.settings.request_timeout;
        let nonce = curl::nonce();
        let prepared =
            proc::prepare(&curl::argv(url, timeout, &nonce), browser::Reach::Web, ctx).await.map_err(Stop::Host)?;
        let (mut p, _stdin, stdout) = proc::Proc::spawn(prepared, false)
            .map_err(|e| if e.contains("not installed") { Stop::Net(curl::Failure::NoCurl) } else { Stop::Host(e) })?;
        let read = proc::read_up_to(stdout, curl::MAX_READ);
        let (raw, over) = tokio::select! {
            r = tokio::time::timeout(timeout + Duration::from_secs(5), read) => r.unwrap_or_else(|_| {
                p.kill();
                (Vec::new(), false)
            }),
            () = ctx.cancel.cancelled() => {
                p.kill();
                drop(p.end().await);
                return Err(Stop::Cancelled);
            }
        };
        if over {
            p.kill();
        }
        let ended = p.end().await;
        if let Some(problem) = ended.cleanup {
            return Err(Stop::Host(problem));
        }
        if over {
            return Err(Stop::Net(curl::Failure::TooLarge));
        }
        let (report, body) = curl::parse(&ended.stderr, &nonce, &raw);
        if let Some(failure) = curl::failure(ended.code(), &report, url, timeout) {
            return Err(Stop::Net(failure));
        }
        if body.len() > max_body {
            return Err(Stop::Net(curl::Failure::TooLarge));
        }
        Ok(Got { report, body: body.to_vec() })
    }
}

#[cfg(test)]
mod tests;
