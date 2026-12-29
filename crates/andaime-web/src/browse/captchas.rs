//! What a call does about a captcha, and what it says of it.

use super::wall::WALL_BUDGET;
use super::{BrowseError, CaptchaMethod, Driver};
use crate::captcha::{Detected, Kind};
use crate::captcha_solver::Service;
use crate::cdp::Transport;
use crate::{captcha, captcha_solver};
use serde_json::{Value, json};
use std::time::Duration;

/// How long one free captcha attempt runs when the caller asks for it.
const ATTEMPT_BUDGET: Duration = Duration::from_secs(25);
/// The same for a check that greets the page the call just arrived on.
const AUTO_BUDGET: Duration = Duration::from_secs(10);

/// The same for a wall that greets the page on arrival, so a plain `browse` call clears it
/// without the model having to ask again (and a later explicit attempt still fits the budget).
const AUTO_WALL_BUDGET: Duration = Duration::from_secs(60);

impl<'g, T: Transport> Driver<'g, T> {
    /// Finds a captcha that greets the page the call just arrived on and tries the free pass
    /// once, for a short budget. A check that remains is reported for the model to ask for
    /// `solve` (when a service is set up) or move on.
    pub(super) async fn auto_captcha(&mut self, timeout: Duration) -> Result<(), BrowseError> {
        let Some(d) = self.detect_captcha().await else { return Ok(()) };
        if !d.found() {
            return Ok(());
        }
        let Some(kind) = d.kind else { return Ok(()) };
        if d.passed {
            self.out.captcha = Some(json!({"kind": kind.id(), "state": "passed", "method": "auto"}));
            return Ok(());
        }
        let greets = kind == Kind::CloudflareChallenge
            || (d.challenge.is_none() && (d.checkbox.is_some() || d.widget.is_some()));
        if !greets {
            self.out.notes.push(format!("{} Use {{\"captcha\": \"auto\"}} to try it.", d.describe()));
            self.out.captcha = Some(json!({"kind": kind.id(), "state": captcha_state(&d), "method": "auto"}));
            return Ok(());
        }
        let (passed, clicks) = if kind == Kind::CloudflareChallenge {
            self.solve_wall(AUTO_WALL_BUDGET).await
        } else {
            self.free_click(kind, AUTO_BUDGET).await
        };
        if passed {
            self.out.notes.push(format!("captcha: the {} passed for free ({})", kind.label(), click_phrase(clicks)));
            self.out.captcha = Some(json!({"kind": kind.id(), "state": "passed", "method": "auto"}));
            if self.out.refused.is_none() {
                self.settle(timeout).await?;
            }
        } else {
            let after = self.detect_captcha().await.unwrap_or_default();
            let challenge = after.challenge.is_some();
            let next = if matches!(kind, Kind::HCaptcha | Kind::CloudflareChallenge) {
                "the free attempt is all there is for it: use another source"
            } else {
                "use {\"captcha\": \"solve\"} when a solving service is set up on the worker, or another source"
            };
            self.out.notes.push(format!(
                "captcha: the {} did not pass{}; {next}",
                kind.label(),
                if challenge { " (it shows a challenge)" } else { "" }
            ));
            self.out.captcha = Some(
                json!({"kind": kind.id(), "state": if challenge { "challenge" } else { "waiting" }, "method": "auto"}),
            );
        }
        Ok(())
    }

    /// The `captcha` action: detect, then the free attempt or the paid solver.
    pub(super) async fn captcha_action(
        &mut self,
        method: CaptchaMethod,
        timeout: Duration,
    ) -> Result<Result<(), String>, BrowseError> {
        let Some(d) = self.detect_captcha().await else {
            self.out.notes.push("the page could not be read for a captcha".to_owned());
            return Ok(Ok(()));
        };
        let Some(kind) = d.kind else {
            self.out.captcha = Some(json!({"kind": null, "state": "none", "method": method.id()}));
            self.out.notes.push("no captcha found on the page".to_owned());
            return Ok(Ok(()));
        };
        if d.passed {
            self.out.captcha = Some(json!({"kind": kind.id(), "state": "passed", "method": method.id()}));
            self.out.notes.push(format!("captcha: the {} has passed already", kind.label()));
            return Ok(Ok(()));
        }
        match method {
            CaptchaMethod::Auto => {
                let (passed, clicks) = if kind == Kind::CloudflareChallenge {
                    self.solve_wall(WALL_BUDGET).await
                } else {
                    self.free_click(kind, ATTEMPT_BUDGET).await
                };
                if passed {
                    self.out.captcha = Some(json!({"kind": kind.id(), "state": "passed", "method": "auto"}));
                    self.out.notes.push(format!(
                        "captcha: the {} passed for free ({})",
                        kind.label(),
                        click_phrase(clicks)
                    ));
                    if self.out.refused.is_none() {
                        self.settle(timeout).await?;
                    }
                    return Ok(Ok(()));
                }
                let after = self.detect_captcha().await.unwrap_or_default();
                let challenge = after.challenge.is_some();
                self.out.captcha = Some(
                    json!({"kind": kind.id(), "state": if challenge { "challenge" } else { "waiting" }, "method": "auto"}),
                );
                let why = if challenge {
                    ": it shows a challenge (images or a puzzle)"
                } else if clicks > 0 {
                    " after a click on its checkbox"
                } else {
                    " yet"
                };
                let next = if matches!(kind, Kind::HCaptcha | Kind::CloudflareChallenge) {
                    "the free attempt is all there is for it: use another source"
                } else {
                    "try {\"captcha\": \"solve\"} when a solving service is set up on the worker, or use another source"
                };
                self.out.notes.push(format!("captcha: the {} did not pass{why}; {next}", kind.label()));
                Ok(Ok(()))
            }
            CaptchaMethod::Solve => match self.paid_solve(kind, &d).await {
                Ok(text) => {
                    if self.out.refused.is_none() {
                        self.settle(timeout).await?;
                    }
                    self.out.notes.push(text);
                    Ok(Ok(()))
                }
                Err(e) => {
                    self.out.captcha = Some(json!({"kind": kind.id(), "state": "failed", "method": "solve"}));
                    Ok(Err(e))
                }
            },
        }
    }

    /// The paid solve: asks the configured service (reCAPTCHA v2/v3/Enterprise and Turnstile
    /// only, never the Cloudflare "Just a moment" page or hCaptcha), under the daily cap, then
    /// hands the token to the page. Nothing is sent unless a key and a spend file are configured.
    async fn paid_solve(&mut self, kind: Kind, d: &Detected) -> Result<String, String> {
        if matches!(kind, Kind::CloudflareChallenge | Kind::HCaptcha) {
            return Err(captcha_solver::unsupported(Service::TwoCaptcha, kind));
        }
        // A cloned setup: the driver is borrowed mutably below.
        let solver = self.captcha.solver.clone();
        let Some(service) = solver.service() else {
            return Err(
                "no captcha solving service is set up on this worker: set TWOCAPTCHA_API_KEY or CAPMONSTER_API_KEY (and \
                 ANDAIME_CAPTCHA_SERVICE when both are set) in the worker's environment; the free attempt is \
                 {\"captcha\": \"auto\"}, or use another source"
                    .to_owned(),
            );
        };
        let cap = solver.daily_cap_usd();
        if cap <= 0.0 || !cap.is_finite() {
            return Err("paid captcha solving is turned off on this worker (ANDAIME_CAPTCHA_DAILY_CAP_USD=0): use \
                 {\"captcha\": \"auto\"} or another source"
                .to_owned());
        }
        let Some(price) = captcha_solver::max_price(service, kind) else {
            return Err(captcha_solver::unsupported(service, kind));
        };
        let Some(spend) = solver.spend() else {
            return Err("paid captcha solving needs a data directory to record today's spend; none is set".to_owned());
        };
        let site_key = d.site_key.clone().unwrap_or_default();
        if site_key.is_empty() {
            return Err(format!(
                "the {}'s site key was not found on the page, so it cannot be sent to a service; use another source",
                kind.label()
            ));
        }
        let url = self.current_url().await;
        let task = captcha_solver::Task {
            kind,
            page_url: captcha_solver::page_address(&url),
            site_key,
            user_agent: self.user_agent.clone(),
            action: d.action.clone(),
            enterprise_s: None,
        };
        if let Err(spent) = spend.reserve(price, cap) {
            return Err(format!(
                "today's captcha budget is used up ({} of {}; raise ANDAIME_CAPTCHA_DAILY_CAP_USD on the worker); use \
                 {{\"captcha\": \"auto\"}} or another source",
                usd(spent),
                usd(cap)
            ));
        }
        let solved = match captcha_solver::solve(&solver, service, &task).await {
            Ok(s) => s,
            Err(e) => {
                // A task the service got may be charged for even when it failed or timed out: it
                // stays counted at its list price.
                spend.settle(price, if e.created { price } else { 0.0 });
                return Err(format!("{e}. Nothing was handed to the page"));
            }
        };
        spend.settle(price, solved.cost_usd);
        if kind == Kind::Turnstile {
            for backend in &d.turnstile_inputs {
                let _ = self.set_turnstile_value(*backend, &solved.token).await;
            }
        }
        let did =
            self.eval(&captcha::inject_js(&solved.token, kind, d.callback.as_deref())).await.unwrap_or(Value::Null);
        let callback = did.as_array().is_some_and(|a| a.iter().any(|v| v.as_str() == Some("callback")));
        let cost =
            if solved.reported { usd(solved.cost_usd) } else { format!("{} (list price)", usd(solved.cost_usd)) };
        let spent = spend.today();
        self.out.captcha = Some(json!({
            "kind": kind.id(), "state": "passed", "method": "solve",
            "cost_usd": solved.cost_usd, "service": service.id(),
        }));
        Ok(format!(
            "captcha: the {} solved by {} for {cost}; the token is in the page{}. Today's solving spend: {} of {}.",
            kind.label(),
            service.label(),
            if callback { " and its callback was called" } else { "'s response field (submit the form now)" },
            usd(spent),
            usd(cap)
        ))
    }
}

/// Dollars as people write them: cents for whole amounts, up to five places for fractions of a
/// cent ($1.00, $0.0013, $0.00145).
fn usd(x: f64) -> String {
    if !x.is_finite() || x <= 0.0 || x >= 0.995 {
        return format!("${x:.2}");
    }
    let s = format!("{x:.5}");
    format!("${}", s.trim_end_matches('0').trim_end_matches('.'))
}

/// How the free pass ended, for a note.
fn click_phrase(clicks: u32) -> String {
    match clicks {
        0 => "it cleared on its own".to_owned(),
        1 => "after one click on its checkbox".to_owned(),
        n => format!("after {n} clicks on its checkbox"),
    }
}

/// A short state name for metadata.
fn captcha_state(d: &Detected) -> &'static str {
    if d.passed {
        "passed"
    } else if d.challenge.is_some() {
        "challenge"
    } else {
        "waiting"
    }
}

#[cfg(test)]
#[path = "captchas_tests.rs"]
mod tests;
