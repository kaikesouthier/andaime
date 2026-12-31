//! The list of what wants a person's eye, and where each line of it leads.

use super::issue::{HealthIssue, IssueSeverity, RunHealth};
use super::shape::{At, Attention, Limit, Link};
use super::thresholds::IDLE_NO_WORK;
use crate::run::desk::rules::Item;
use andaime_provider::{Bound, LimiterSnapshot};
use andaime_store::{EventRow, Level};

/// Items in the attention list.
pub(super) const MAX_ATTENTION: usize = 6;

/// What holds the machine back right now, if a provider's queue is waiting.
pub(super) fn limit_now(s: &LimiterSnapshot) -> Option<Limit> {
    let waiting = s.queued_bulk + s.queued_control;
    let link = "/providers".to_owned();
    let recent_cut = s.last_cut.as_ref().filter(|c| c.secs_ago < 600.0);
    if let Some(cut) = recent_cut
        && (waiting > 0 || s.paused_ms > 0)
    {
        return Some(Limit {
            title: "Limit right now: request rate.".into(),
            detail: format!(
                "The {} provider was cut from {} to {} requests a second after a burst of 429s; {waiting} agents wait \
                 for a request token, not for a slot.",
                s.provider,
                fmt_rate(cut.from_rps),
                fmt_rate(cut.to_rps),
            ),
            link,
        });
    }
    if waiting == 0 {
        return None;
    }
    match s.bound {
        Some(Bound::Concurrency) => Some(Limit {
            title: "Limit right now: API concurrency.".into(),
            detail: format!(
                "All {} streams of the {} provider are busy; {waiting} agents queue for a slot.",
                s.max_concurrency, s.provider
            ),
            link,
        }),
        Some(Bound::Tokens) => Some(Limit {
            title: "Limit right now: tokens per minute.".into(),
            detail: format!(
                "The {} provider's token budget is spent for this minute; {waiting} agents wait.",
                s.provider
            ),
            link,
        }),
        _ => None,
    }
}

/// The panel's pages, as event links name them. `overview` is the root page.
const PANEL_PAGES: [&str; 9] =
    ["/", "/agents", "/tasks", "/fleet", "/network", "/providers", "/improve", "/skills", "/settings"];

/// The panel page an event's link opens, or `None` when it names none. The Overview's old
/// `overview` link is its root.
fn event_href(link: &str) -> Option<String> {
    let link = link.trim();
    if link.is_empty() {
        return None;
    }
    let path = match link {
        "overview" | "/overview" => "/",
        l if l.starts_with('/') => l,
        l => return event_href(&format!("/{l}")),
    };
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    PANEL_PAGES.contains(&path).then(|| path.to_owned())
}

fn attention_from_event(e: EventRow) -> Attention {
    let links = event_href(&e.link).map(|href| vec![Link { label: "Open", href }]).unwrap_or_default();
    Attention { level: e.level, title: e.title, detail: e.detail, at: Some(At::Ms(e.at)), links, count: None }
}

pub(super) fn attention_from_item(i: Item) -> Attention {
    let count = (i.count > 1).then_some(i.count);
    Attention { count, ..attention_from_event(i.event) }
}

/// A live health issue as an attention item.
pub(super) fn health_attention(i: &HealthIssue) -> Attention {
    let mut detail = i.detail.clone();
    if let Some(line) = i.remediation_line() {
        detail.push_str(&format!(" — {line}"));
    }
    Attention {
        level: match i.severity {
            IssueSeverity::Bad => Level::Bad,
            IssueSeverity::Warn => Level::Warn,
            IssueSeverity::Constrained => Level::Note,
        },
        title: i.title.clone(),
        detail,
        at: i.since_ms.map(At::Ms),
        links: i.links.clone(),
        count: None,
    }
}

/// The most severe health issue as a limit banner, when one is worth showing.
pub(super) fn health_limit(health: &RunHealth) -> Option<Limit> {
    health_limit_of(health.issues.iter())
}

/// The most severe of `issues` as a limit banner, when one is worth showing.
pub(super) fn health_limit_of<'a>(issues: impl IntoIterator<Item = &'a HealthIssue>) -> Option<Limit> {
    let issue = issues.into_iter().find(|i| i.id != IDLE_NO_WORK)?;
    let mut detail = issue.detail.clone();
    if let Some(line) = issue.remediation_line() {
        detail.push_str(&format!(" — {line}"));
    }
    Some(Limit {
        title: issue.title.clone(),
        detail,
        link: issue.links.first().map_or_else(|| "/".to_owned(), |l| l.href.clone()),
    })
}

fn fmt_rate(v: f64) -> String {
    if (v - v.round()).abs() < 0.05 { format!("{v:.0}") } else { format!("{v:.1}") }
}

/// A link of the sample run.
pub(super) fn link(label: &'static str, href: &str) -> Link {
    Link { label, href: href.to_owned() }
}

/// An attention item of the sample run.
pub(super) fn attention(level: Level, title: &str, detail: &str, links: Vec<Link>) -> Attention {
    Attention { level, title: title.to_owned(), detail: detail.to_owned(), at: None, links, count: None }
}

#[cfg(test)]
#[path = "attention_tests.rs"]
mod tests;
