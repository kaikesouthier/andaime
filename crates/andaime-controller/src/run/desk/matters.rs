//! The owner's matters: what may reach them, and whether a text is about it.

use super::args::err;
use andaime_agent::HostResult;
use andaime_store::Matter;
use serde_json::Value;

/// The owner's matters, for prompts and refusals.
pub(crate) const MATTERS: &str = "spend (the budget, its cap, the balance), scope (the goal, going past the milestone), \
                                  approval (accounts, DNS, real payments, publishing, legal text, production machines, \
                                  mail), security (a finding, a sandbox problem) or infrastructure (a worker, machine or \
                                  port only the owner can provide)";

/// The matter a card or question names: one of the owner's, or a refusal that says to decide.
pub(crate) fn matter_arg(args: &Value) -> Result<Matter, HostResult> {
    let name = args.get("matter").and_then(Value::as_str).unwrap_or_default();
    name.parse().map_err(|_| {
        err(format!(
            "`{name}` is not a matter for the owner. Only {MATTERS} reach the owner. Everything else is the \
             machine's to resolve: decide it yourself."
        ))
    })
}

/// The words that show a text is about `matter`: a question for the owner must name its
/// matter (the budget, the goal, the account, the finding, the worker).
fn matter_words(matter: Matter) -> &'static [&'static str] {
    match matter {
        Matter::Spend => &[
            "budget", "cap", "spend", "spending", "spent", "dollar", "cost", "balance", "money", "price", "paid",
            "bill",
        ],
        Matter::Scope => {
            &["scope", "goal", "milestone", "phase", "feature", "requirement", "spec", "roadmap", "deliverable", "wind"]
        }
        Matter::Approval => &[
            "account",
            "dns",
            "domain",
            "payment",
            "publish",
            "legal",
            "terms",
            "license",
            "licence",
            "production",
            "port",
            "mail",
            "email",
            "smtp",
            "register",
            "registrar",
            "signup",
            "deploy",
            "release",
            "launch",
            "approve",
            "approval",
            "card",
            "customer",
            "contract",
        ],
        Matter::Security => &[
            "security",
            "secret",
            "credential",
            "token",
            "key",
            "password",
            "sandbox",
            "vulnerab",
            "leak",
            "exposure",
            "exposed",
            "attack",
            "breach",
            "cve",
            "malware",
            "privilege",
            "escape",
            "egress",
            "firewall",
            "enrollment",
        ],
        Matter::Infrastructure => &[
            "worker",
            "machine",
            "server",
            "hardware",
            "host",
            "node",
            "port",
            "disk",
            "memory",
            "ram",
            "cpu",
            "gpu",
            "docker",
            "image",
            "network",
            "firewall",
            "vm",
            "vps",
            "hypervisor",
            "storage",
            "bandwidth",
            "offline",
            "model",
        ],
    }
}

/// Whether `text` names `matter`. A word matches a keyword it equals, its plural, or (for a
/// keyword of five letters or more) any word it begins; a dollar sign is about spend; `M1` and
/// the like are milestones.
#[must_use]
pub fn fits_matter(matter: Matter, text: &str) -> bool {
    let lower = text.to_lowercase();
    if matter == Matter::Spend && lower.contains('$') {
        return true;
    }
    let milestone = |w: &str| {
        let mut c = w.chars();
        c.next() == Some('m') && c.next().is_some_and(|d| d.is_ascii_digit()) && c.all(|d| d.is_ascii_digit())
    };
    lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).any(|w| {
        (matter == Matter::Scope && milestone(w))
            || matter_words(matter)
                .iter()
                .any(|k| w == *k || w.strip_suffix('s') == Some(k) || (k.len() >= 5 && w.starts_with(k)))
    })
}

/// The refusal for a question that is the machine's to resolve.
pub(crate) fn not_the_owners(matter: Matter) -> HostResult {
    err(format!(
        "this does not read as a {matter} matter, and only {MATTERS} reach the owner: name what it is about (the \
         budget, the goal or milestone, the account, the finding, the worker). Stuck or paused agents, failed tools, \
         sent-back or held tasks, re-plans, flaky checks, timeouts and idle agents are the machine's: decide them \
         yourself."
    ))
}
