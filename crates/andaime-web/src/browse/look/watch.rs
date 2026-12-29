//! What the page that is open loads: whose it is, and what of it failed.

use super::report::{Kind, Problem};
use crate::browse::{Driver, Gate, shorten_line, text};
use crate::cdp::Transport;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use url::{Host, Url};

/// Lets the tab open documents of the agent's own server only.
pub(super) struct OwnPages {
    pub(super) port: Option<u16>,
}

#[async_trait]
impl Gate for OwnPages {
    async fn admit(&mut self, url: &Url) -> Result<(), String> {
        if own(url, self.port) {
            Ok(())
        } else {
            Err("`look` shows only the pages of the server it started, and this is somewhere else".to_owned())
        }
    }
}

/// Whether `url` is on the agent's server: this machine (by any of its names) and its port.
pub(super) fn own(url: &Url, port: Option<u16>) -> bool {
    let here = match url.host() {
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    here && matches!(url.scheme(), "http" | "ws") && url.port_or_known_default() == port
}

/// What the page that is open loads.
#[derive(Debug, Default)]
pub(in crate::browse) struct Watch {
    pub(super) port: Option<u16>,
    /// The tab's main frame: its document's own answer is the view's status, not a failure.
    pub(super) frame: String,
    pub(super) requests: HashMap<String, (String, Url)>,
    pub(super) hosts: BTreeMap<String, bool>,
    pub(super) failed: Vec<String>,
    /// The browser asked for `/favicon.ico` and there is none.
    pub(super) no_icon: bool,
}

impl Watch {
    /// Takes in one event of the page's session.
    pub(in crate::browse) fn event(&mut self, method: &str, params: &Value) {
        let id = text(params, "requestId");
        match method {
            "Network.requestWillBeSent" => {
                let Some(url) = params.pointer("/request/url").and_then(Value::as_str) else { return };
                let Some(url) = Url::parse(url).ok().filter(Url::has_host) else { return };
                if !own(&url, self.port) {
                    self.hosts.entry(host_of(&url)).or_insert(false);
                }
                let method = params.pointer("/request/method").and_then(Value::as_str).unwrap_or("GET");
                self.requests.insert(id.to_owned(), (method.to_owned(), url));
            }
            "Network.responseReceived" => {
                let status = params.pointer("/response/status").and_then(Value::as_u64).unwrap_or(0);
                let page = text(params, "type") == "Document" && text(params, "frameId") == self.frame;
                if status < 400 || page {
                    return;
                }
                let Some((method, url)) = self.requests.remove(id) else { return };
                if url.path() == "/favicon.ico" {
                    self.no_icon = true;
                } else if own(&url, self.port) {
                    self.fail(format!("{method} {} answered {status}", shown(&url)));
                } else {
                    self.hosts.insert(host_of(&url), true);
                }
            }
            "Network.loadingFailed" => {
                let Some((method, url)) = self.requests.remove(id) else { return };
                let why = text(params, "errorText");
                if let Some(rule) = params.get("blockedReason").and_then(Value::as_str) {
                    self.fail(format!(
                        "{method} {} was blocked by the browser ({rule})",
                        shorten_line(url.as_str(), 160)
                    ));
                } else if why == "net::ERR_ABORTED" || params.get("canceled").and_then(Value::as_bool) == Some(true) {
                    // The page itself let go of it.
                } else if own(&url, self.port) {
                    self.fail(format!("{method} {} failed: {why}", shown(&url)));
                } else {
                    self.hosts.insert(host_of(&url), true);
                }
            }
            _ => {}
        }
    }

    fn fail(&mut self, what: String) {
        if self.failed.len() < 50 && !self.failed.contains(&what) {
            self.failed.push(what);
        }
    }
}

fn host_of(url: &Url) -> String {
    url.host_str().unwrap_or_default().to_owned()
}

/// A URL of the agent's server, without the part that is the same everywhere.
pub(super) fn shown(url: &Url) -> String {
    let path = url.query().map_or_else(|| url.path().to_owned(), |q| format!("{}?{q}", url.path()));
    shorten_line(&path, 160)
}

impl<T: Transport> Driver<'_, T> {
    /// The page's own errors and what it could not load.
    pub(super) fn loading_problems(&mut self, problems: &mut Vec<Problem>) {
        if let Some(own) = &mut self.own {
            let failed = std::mem::take(&mut own.failed);
            problems.extend(failed.into_iter().map(|what| Problem::new(Kind::FailedRequest, what, 1)));
            if std::mem::take(&mut own.no_icon) {
                problems.push(Problem::new(Kind::MissingIcon, "the site has no icon: /favicon.ico answers 404", 1));
            }
        }
        // A failed request also shows in the console: it is told once, with what failed.
        let errors = std::mem::take(&mut self.out.console_errors);
        let errors = errors.into_iter().filter(|e| !e.starts_with("Failed to load resource"));
        problems.extend(errors.map(|e| Problem::new(Kind::ConsoleError, e, 1)));
    }
}
