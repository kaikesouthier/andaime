//! Paid captcha solving: 2Captcha and CapMonster Cloud behind one interface (their APIs are both
//! the createTask / getTaskResult JSON shape). Proxyless tasks only: the service gets the page
//! address (without query, fragment or credentials), the site key, the challenge parameters and
//! the browser's own user agent, never cookies or the worker's address. Off unless the worker's
//! owner configured a key in its environment.
//!
//! Prices are each service's list price per solve (read 2026-12-13 from the providers' published
//! price pages). The most a solve can cost is set aside first; 2Captcha
//! reports the real cost of each task, CapMonster does not (its list price is recorded).
//!
//! Adapted from Codado's `crates/codado-tools/src/browser/solver.rs` (MIT, same author), cut to
//! Andaime's rules: keys and the daily cap come from the worker's environment, no Settings UI and
//! no cancel token (the call's own cancellation drops the future).

use crate::captcha::Kind;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

/// A solving service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    TwoCaptcha,
    CapMonster,
}

/// Every service Andaime can talk to.
pub const SERVICES: [Service; 2] = [Service::TwoCaptcha, Service::CapMonster];

impl Service {
    /// The service's short name (`2captcha`, `capmonster`).
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::TwoCaptcha => "2captcha",
            Self::CapMonster => "capmonster",
        }
    }

    /// Parses `2captcha` / `capmonster` (case, spaces, `-` and `_` ignored).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace([' ', '-', '_'], "").as_str() {
            "2captcha" | "twocaptcha" => Some(Self::TwoCaptcha),
            "capmonster" | "capmonstercloud" => Some(Self::CapMonster),
            _ => None,
        }
    }

    /// The service's name for people.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::TwoCaptcha => "2Captcha",
            Self::CapMonster => "CapMonster Cloud",
        }
    }

    /// The environment variable holding its key.
    #[must_use]
    pub fn key_var(self) -> &'static str {
        match self {
            Self::TwoCaptcha => "TWOCAPTCHA_API_KEY",
            Self::CapMonster => "CAPMONSTER_API_KEY",
        }
    }

    fn default_base(self) -> &'static str {
        match self {
            Self::TwoCaptcha => "https://api.2captcha.com",
            Self::CapMonster => "https://api.capmonster.cloud",
        }
    }

    /// Seconds between result polls (2Captcha asks for at least 5, CapMonster for at least 2).
    fn poll_every(self) -> Duration {
        match self {
            Self::TwoCaptcha => Duration::from_secs(5),
            Self::CapMonster => Duration::from_secs(3),
        }
    }
}

/// The most one solve of `kind` costs at `service`, in USD; `None` when no task is sent to it
/// (hCaptcha: no mainstream service; the Cloudflare interstitial: not sent to any service).
#[must_use]
pub fn max_price(service: Service, kind: Kind) -> Option<f64> {
    match (service, kind) {
        (_, Kind::HCaptcha | Kind::CloudflareChallenge) => None,
        (Service::TwoCaptcha, Kind::Turnstile) => Some(0.00145),
        (Service::TwoCaptcha, _) => Some(0.00299),
        (Service::CapMonster, Kind::RecaptchaV2 { enterprise: true, .. }) => Some(0.0010),
        (Service::CapMonster, Kind::RecaptchaV2 { .. }) => Some(0.0006),
        (Service::CapMonster, Kind::RecaptchaV3 { enterprise: true }) => Some(0.0015),
        (Service::CapMonster, Kind::RecaptchaV3 { .. }) => Some(0.0009),
        (Service::CapMonster, Kind::Turnstile) => Some(0.0013),
    }
}

/// Why `service` cannot solve `kind`, for the model.
#[must_use]
pub fn unsupported(service: Service, kind: Kind) -> String {
    match kind {
        Kind::HCaptcha => "no mainstream solving service offers hCaptcha: try the free checkbox with \
             {\"captcha\": \"auto\"}, or use another source"
            .to_owned(),
        Kind::CloudflareChallenge => "the Cloudflare \"Just a moment\" check is not sent to a solving \
             service: try the free attempt with {\"captcha\": \"auto\"}, or use another source"
            .to_owned(),
        _ => format!("{} cannot solve a {}.", service.label(), kind.label()),
    }
}

/// One challenge to solve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub kind: Kind,
    pub page_url: String,
    pub site_key: String,
    /// The browser's own user agent (sent with Turnstile tasks).
    pub user_agent: String,
    /// reCAPTCHA v3 / Turnstile `action`.
    pub action: Option<String>,
    /// reCAPTCHA Enterprise `s` value.
    pub enterprise_s: Option<String>,
}

/// A solve that succeeded.
#[derive(Clone, Debug, PartialEq)]
pub struct Solved {
    pub token: String,
    /// What the solve cost: the service's own figure, else its list price.
    pub cost_usd: f64,
    /// Whether `cost_usd` came from the service.
    pub reported: bool,
}

/// A solve that failed: why, and whether the service had a task by then (one it may charge for).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failed {
    pub message: String,
    pub created: bool,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The page address a service is told: its origin and path, never its query or fragment (they
/// can carry tokens; the service checks the site key against the host).
#[must_use]
pub fn page_address(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            u.set_query(None);
            u.set_fragment(None);
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.to_string()
        }
        Err(_) => String::new(),
    }
}

/// The worker's solving setup: the services' keys, which service to use, the daily cap and where
/// the day's spend is recorded. Keys never appear in the config file or in logs.
#[derive(Clone, Default)]
pub struct Solver {
    two_captcha: Option<String>,
    capmonster: Option<String>,
    /// `ANDAIME_CAPTCHA_SERVICE`: which service to use when both keys are set.
    service: Option<Service>,
    /// `ANDAIME_CAPTCHA_DAILY_CAP_USD`; `0` turns paid solving off.
    daily_cap_usd: f64,
    spend: Option<Spend>,
    /// Tests: talk to another base URL (the service's own API otherwise).
    endpoints: Vec<(Service, String)>,
    poll_override: Option<Duration>,
}

impl std::fmt::Debug for Solver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = |key: &Option<String>| key.as_ref().map(|_| "<redacted>");
        f.debug_struct("Solver")
            .field("two_captcha", &redacted(&self.two_captcha))
            .field("capmonster", &redacted(&self.capmonster))
            .field("service", &self.service)
            .field("daily_cap_usd", &self.daily_cap_usd)
            .field("spend", &self.spend)
            .field("endpoints", &self.endpoints)
            .field("poll_override", &self.poll_override)
            .finish()
    }
}

impl Solver {
    /// Reads the worker's environment: `TWOCAPTCHA_API_KEY` and `CAPMONSTER_API_KEY` (the keys),
    /// `ANDAIME_CAPTCHA_SERVICE` (`2captcha` or `capmonster`, optional; with one key set it is
    /// inferred) and `ANDAIME_CAPTCHA_DAILY_CAP_USD` (default 1.0; 0 turns paid solving off). The
    /// day's spend is recorded at `spend_path`, when given.
    #[must_use]
    pub fn from_env(spend_path: Option<PathBuf>) -> Self {
        let key = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        let cap = std::env::var("ANDAIME_CAPTCHA_DAILY_CAP_USD")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(1.0);
        Self {
            two_captcha: key("TWOCAPTCHA_API_KEY"),
            capmonster: key("CAPMONSTER_API_KEY"),
            service: std::env::var("ANDAIME_CAPTCHA_SERVICE").ok().and_then(|v| Service::parse(&v)),
            daily_cap_usd: cap,
            spend: spend_path.map(Spend::new),
            endpoints: Vec::new(),
            poll_override: None,
        }
    }

    /// Tests: a key for `service`.
    #[must_use]
    pub fn with_key(mut self, service: Service, key: impl Into<String>) -> Self {
        match service {
            Service::TwoCaptcha => self.two_captcha = Some(key.into()),
            Service::CapMonster => self.capmonster = Some(key.into()),
        }
        self
    }

    /// Tests: pick `service` when several keys are set.
    #[must_use]
    pub fn with_service(mut self, service: Service) -> Self {
        self.service = Some(service);
        self
    }

    /// Tests: the daily cap in USD.
    #[must_use]
    pub fn with_daily_cap(mut self, usd: f64) -> Self {
        self.daily_cap_usd = usd;
        self
    }

    /// Tests: where today's spend is recorded.
    #[must_use]
    pub fn with_spend(mut self, spend: Spend) -> Self {
        self.spend = Some(spend);
        self
    }

    /// Tests: talk to `base` instead of the service, polling every `poll`.
    #[must_use]
    pub fn with_endpoint(mut self, service: Service, base: impl Into<String>, poll: Duration) -> Self {
        self.endpoints.retain(|(s, _)| *s != service);
        self.endpoints.push((service, base.into().trim_end_matches('/').to_owned()));
        self.poll_override = Some(poll);
        self
    }

    /// The key in effect for `service`, if any. Never logged.
    #[must_use]
    pub fn key(&self, service: Service) -> Option<&str> {
        match service {
            Service::TwoCaptcha => self.two_captcha.as_deref(),
            Service::CapMonster => self.capmonster.as_deref(),
        }
        .filter(|k| !k.trim().is_empty())
    }

    /// Which service to use: `ANDAIME_CAPTCHA_SERVICE` when set and keyed, else the only one with
    /// a key. `None` when no service is set up, or when both keys are set with no choice made.
    #[must_use]
    pub fn service(&self) -> Option<Service> {
        match self.service {
            Some(s) if self.key(s).is_some() => Some(s),
            Some(_) => None,
            None => match (self.key(Service::TwoCaptcha).is_some(), self.key(Service::CapMonster).is_some()) {
                (true, false) => Some(Service::TwoCaptcha),
                (false, true) => Some(Service::CapMonster),
                _ => None,
            },
        }
    }

    /// The daily cap in USD (`0` turns paid solving off).
    #[must_use]
    pub fn daily_cap_usd(&self) -> f64 {
        self.daily_cap_usd
    }

    /// Where the day's spend is recorded.
    #[must_use]
    pub fn spend(&self) -> Option<&Spend> {
        self.spend.as_ref()
    }

    fn base(&self, service: Service) -> String {
        self.endpoints
            .iter()
            .find(|(s, _)| *s == service)
            .map_or_else(|| service.default_base().to_owned(), |(_, b)| b.clone())
    }

    fn overridden(&self, service: Service) -> bool {
        self.endpoints.iter().any(|(s, _)| *s == service)
    }

    fn poll(&self, service: Service) -> Duration {
        self.poll_override.unwrap_or_else(|| service.poll_every())
    }
}

/// The createTask body's `task` for `t` at `service`.
///
/// # Errors
/// `service` does not solve `t.kind` (hCaptcha, the Cloudflare interstitial).
pub fn task_json(service: Service, t: &Task) -> Result<Value, String> {
    if max_price(service, t.kind).is_none() {
        return Err(unsupported(service, t.kind));
    }
    let mut task = match (service, t.kind) {
        (Service::TwoCaptcha, Kind::RecaptchaV2 { enterprise: true, invisible }) => {
            json!({"type": "RecaptchaV2EnterpriseTaskProxyless", "websiteURL": t.page_url, "websiteKey": t.site_key, "isInvisible": invisible})
        }
        (Service::TwoCaptcha, Kind::RecaptchaV2 { invisible, .. }) => {
            json!({"type": "RecaptchaV2TaskProxyless", "websiteURL": t.page_url, "websiteKey": t.site_key, "isInvisible": invisible})
        }
        (Service::TwoCaptcha, Kind::RecaptchaV3 { enterprise }) => json!({
            "type": "RecaptchaV3TaskProxyless", "websiteURL": t.page_url, "websiteKey": t.site_key,
            // 2Captcha requires one of 0.3, 0.7, 0.9; 0.3 is the cheap tier and what most sites accept.
            "minScore": 0.3, "isEnterprise": enterprise,
        }),
        (Service::TwoCaptcha, Kind::Turnstile) => {
            json!({"type": "TurnstileTaskProxyless", "websiteURL": t.page_url, "websiteKey": t.site_key, "userAgent": t.user_agent})
        }
        (Service::CapMonster, Kind::RecaptchaV2 { enterprise: true, .. }) => {
            json!({"type": "RecaptchaV2EnterpriseTask", "websiteURL": t.page_url, "websiteKey": t.site_key})
        }
        (Service::CapMonster, Kind::RecaptchaV2 { invisible, .. }) => {
            json!({"type": "RecaptchaV2Task", "websiteURL": t.page_url, "websiteKey": t.site_key, "isInvisible": invisible})
        }
        (Service::CapMonster, Kind::RecaptchaV3 { enterprise: true }) => {
            json!({"type": "RecaptchaV3EnterpriseTask", "websiteURL": t.page_url, "websiteKey": t.site_key, "minScore": 0.3})
        }
        (Service::CapMonster, Kind::RecaptchaV3 { .. }) => {
            json!({"type": "RecaptchaV3TaskProxyless", "websiteURL": t.page_url, "websiteKey": t.site_key, "minScore": 0.3})
        }
        (Service::CapMonster, Kind::Turnstile) => {
            json!({"type": "TurnstileTask", "websiteURL": t.page_url, "websiteKey": t.site_key, "userAgent": t.user_agent})
        }
        (_, Kind::HCaptcha | Kind::CloudflareChallenge) => return Err(unsupported(service, t.kind)),
    };
    if let Some(a) = t.action.as_deref().filter(|a| !a.is_empty()) {
        let key = match (service, t.kind) {
            (_, Kind::RecaptchaV3 { .. }) | (Service::CapMonster, _) => "pageAction",
            (Service::TwoCaptcha, _) => "action",
        };
        if let Some(o) = task.as_object_mut() {
            o.insert(key.to_owned(), json!(a));
        }
    }
    if let Some(s) = t.enterprise_s.as_deref().filter(|s| !s.is_empty())
        && let Some(o) = task.as_object_mut()
    {
        o.insert("enterprisePayload".to_owned(), json!({"s": s}));
    }
    Ok(task)
}

fn client(no_proxy: bool) -> Result<reqwest::Client, String> {
    // No redirect is followed: the key travels in the POST body, and a 307/308 would replay it
    // to another origin. A redirect answer fails instead.
    let builder =
        reqwest::Client::builder().timeout(Duration::from_secs(30)).redirect(reqwest::redirect::Policy::none());
    // A test endpoint is on this machine: never let a proxy in the environment stand in the way.
    let builder = if no_proxy { builder.no_proxy() } else { builder };
    builder.build().map_err(|e| format!("could not start the HTTP client: {e}"))
}

/// The service's error, if the reply is one. Never includes the key.
fn api_error(service: Service, v: &Value) -> Option<String> {
    let id = v.get("errorId").and_then(Value::as_i64).unwrap_or(0);
    if id == 0 {
        return None;
    }
    let code = v.get("errorCode").and_then(Value::as_str).unwrap_or("ERROR");
    let what = match code {
        "ERROR_KEY_DOES_NOT_EXIST" | "ERROR_KEY_DENIED_ACCESS" | "ERROR_WRONG_USER_KEY" => {
            "the API key is wrong: check the worker's environment".to_owned()
        }
        "ERROR_ZERO_BALANCE" => "the account has no balance left: top it up on the service's site".to_owned(),
        "ERROR_CAPTCHA_UNSOLVABLE" => "the service could not solve it".to_owned(),
        "ERROR_NO_SLOT_AVAILABLE" | "ERROR_TOO_MUCH_REQUESTS" => {
            "the service is busy; try again in a minute".to_owned()
        }
        "ERROR_RECAPTCHA_INVALID_SITEKEY" | "ERROR_RECAPTCHA_INVALID_DOMAIN" => {
            "the service says the site key does not belong to this page".to_owned()
        }
        _ => {
            let desc = v.get("errorDescription").and_then(Value::as_str).unwrap_or("");
            let desc: String = desc.chars().take(160).collect();
            format!("{code}{}{}", if desc.is_empty() { "" } else { ": " }, desc)
        }
    };
    Some(format!("{}: {what}", service.label()))
}

async fn post(c: &reqwest::Client, url: &str, body: &Value) -> Result<Value, String> {
    let resp = c
        .post(url)
        .json(body)
        .send()
        .await
        .map_err(|e| format!("could not reach the solving service: {}", without_url(&e)))?;
    let status = resp.status();
    if status.is_redirection() {
        return Err(format!("the solving service answered HTTP {status} with a redirect; it is not followed"));
    }
    let text =
        resp.text().await.map_err(|e| format!("could not read the solving service's answer: {}", without_url(&e)))?;
    serde_json::from_str(&text)
        .map_err(|_| format!("the solving service answered HTTP {status} with something that is not JSON"))
}

fn without_url(e: &reqwest::Error) -> String {
    // reqwest errors carry the URL; the key is in the body, not the URL, but keep messages short.
    let s = e.to_string();
    s.split(" for url").next().unwrap_or(&s).to_owned()
}

/// Solves `task` at `service`. Returns once the token is there, or with the service's reason.
///
/// # Errors
/// No key, an unsupported task, an unreachable service or the service's own refusal. `created`
/// says whether a task may exist at the service (one it may charge for).
pub async fn solve(solver: &Solver, service: Service, task: &Task) -> Result<Solved, Failed> {
    let before = |message: String| Failed { message, created: false };
    let key = solver
        .key(service)
        .ok_or_else(|| before(format!("no {} key is set on this worker ({})", service.label(), service.key_var())))?;
    let task_body = task_json(service, task).map_err(before)?;
    let base = solver.base(service);
    let c = client(solver.overridden(service)).map_err(before)?;
    // A request that went out may have made a task even when its answer did not come back.
    let created = post(&c, &format!("{base}/createTask"), &json!({"clientKey": key, "task": task_body}))
        .await
        .map_err(|message| Failed { message, created: true })?;
    if let Some(e) = api_error(service, &created) {
        return Err(before(e));
    }
    let id = created
        .get("taskId")
        .cloned()
        .filter(|v| !v.is_null())
        .ok_or_else(|| before(format!("{}: no task id in the answer", service.label())))?;
    let after = |message: String| Failed { message, created: true };
    poll_result(&c, &base, key, &id, solver.poll(service), service, task).await.map_err(after)
}

async fn poll_result(
    c: &reqwest::Client,
    base: &str,
    key: &str,
    id: &Value,
    every: Duration,
    service: Service,
    task: &Task,
) -> Result<Solved, String> {
    // At most 120 polls (CapMonster locks accounts that ask more) and three minutes.
    let max_polls = Duration::from_secs(180)
        .as_millis()
        .checked_div(every.as_millis().max(1))
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(120)
        .clamp(1, 120);
    for _ in 0..max_polls {
        tokio::time::sleep(every).await;
        let r = post(c, &format!("{base}/getTaskResult"), &json!({"clientKey": key, "taskId": id})).await?;
        if r.get("errorCode").and_then(Value::as_str) == Some("CAPTCHA_NOT_READY") {
            continue;
        }
        if let Some(e) = api_error(service, &r) {
            return Err(e);
        }
        if r.get("status").and_then(Value::as_str) != Some("ready") {
            continue;
        }
        let sol = r.get("solution").cloned().unwrap_or(Value::Null);
        let token = ["gRecaptchaResponse", "token"]
            .iter()
            .find_map(|k| sol.get(*k).and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        if token.is_empty() {
            return Err(format!("{}: the answer had no token", service.label()));
        }
        let reported = r.get("cost").and_then(|c| c.as_f64().or_else(|| c.as_str().and_then(|s| s.parse().ok())));
        let list = max_price(service, task.kind).unwrap_or(0.0);
        return Ok(Solved { token, cost_usd: reported.unwrap_or(list), reported: reported.is_some() });
    }
    Err(format!("{}: no answer within three minutes", service.label()))
}

/// What was spent on solving, per UTC day, in one file (`<worker data_dir>/web/captcha-spend.json`).
#[derive(Clone, Debug)]
pub struct Spend {
    path: PathBuf,
}

static SPEND_LOCK: Mutex<()> = Mutex::new(());

/// Today's date (UTC) as `YYYY-MM-DD`.
#[must_use]
pub fn utc_day(now: std::time::SystemTime) -> String {
    let secs = now.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(i64::MAX);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

impl Spend {
    /// Today's spend recorded at `path` (the file itself).
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// USD spent today (UTC).
    #[must_use]
    pub fn today(&self) -> f64 {
        let today = utc_day(std::time::SystemTime::now());
        std::fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(|v| v.get("day").and_then(Value::as_str) == Some(today.as_str()))
            .and_then(|v| v.get("usd").and_then(Value::as_f64))
            .unwrap_or(0.0)
    }

    /// Adds `usd` to today's total.
    pub fn add(&self, usd: f64) {
        let _g = SPEND_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.write(self.today() + usd.max(0.0));
    }

    /// Sets aside `usd` of today's `cap` for a solve about to be paid for, or says what is spent
    /// already when that would pass the cap. Checked and counted under one lock, so two calls
    /// solving at once cannot both pass the cap.
    ///
    /// # Errors
    /// The amount already spent today, when `usd` would pass `cap`.
    pub fn reserve(&self, usd: f64, cap: f64) -> Result<(), f64> {
        let _g = SPEND_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let spent = self.today();
        if spent + usd > cap + 1e-9 {
            return Err(spent);
        }
        self.write(spent + usd.max(0.0));
        Ok(())
    }

    /// Replaces a reservation of `reserved` by what the solve cost (`0` for one the service never
    /// got).
    pub fn settle(&self, reserved: f64, cost: f64) {
        let _g = SPEND_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.write((self.today() - reserved.max(0.0)).max(0.0) + cost.max(0.0));
    }

    /// Writes today's total: to a file beside it first, then moved over it, so a crash leaves the
    /// old total or the new one, never half a file.
    fn write(&self, total: f64) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let body = json!({"day": utc_day(std::time::SystemTime::now()), "usd": (total * 1e6).round() / 1e6});
        let tmp = self.path.with_extension(format!("json.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, body.to_string()).is_ok() && std::fs::rename(&tmp, &self.path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

#[cfg(test)]
#[path = "captcha_solver_tests.rs"]
mod tests;
