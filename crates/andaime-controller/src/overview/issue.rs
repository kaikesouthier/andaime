//! A fault of the run as the page and the overseer read it: what is wrong, how it shows and who mends it.

use super::inputs::{AgentStats, GateStats, WorkStats};
use super::shape::Link;
use serde::Serialize;

// ---- Run health: derived from the store's durable state -----------------------------------------

/// The run-level health classification. Ordered from healthy to bad, so precedence is `max`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthOverall {
    #[default]
    Ok,
    Constrained,
    Warn,
    Bad,
}

/// How serious one health issue is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    Constrained,
    Warn,
    Bad,
}

impl IssueSeverity {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Constrained => "constrained",
            Self::Warn => "warn",
            Self::Bad => "bad",
        }
    }
}

/// One safe automatic or owner-confirmed remediation attached to a health issue. A remediation
/// may carry both: what the machine already does by itself (safe, bounded, reversible) and what
/// still needs the owner's confirmation or action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Remediation {
    /// Stable id such as `provider_adaptive_concurrency` or `fleet_add_gate_worker`.
    pub id: String,
    /// What the machine does (or is already doing) by itself; `None` when nothing is automatic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automatic: Option<String>,
    /// What needs the owner's confirmation or action; `None` when the machine handles it all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

impl Remediation {
    /// A remediation the machine handles by itself (safe, bounded, reversible).
    #[must_use]
    pub fn automatic(id: &str, action: impl Into<String>) -> Self {
        Self { id: id.to_owned(), automatic: Some(action.into()), owner: None }
    }

    /// A remediation that needs the owner's confirmation or action.
    #[must_use]
    pub fn owner(id: &str, action: impl Into<String>) -> Self {
        Self { id: id.to_owned(), automatic: None, owner: Some(action.into()) }
    }

    /// Both: what the machine does automatically and what the owner still needs to decide.
    #[must_use]
    pub fn both(id: &str, automatic: impl Into<String>, owner: impl Into<String>) -> Self {
        Self { id: id.to_owned(), automatic: Some(automatic.into()), owner: Some(owner.into()) }
    }
}

/// One derived health issue: a cause, a detail, the evidence, where to look and how to remediate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HealthIssue {
    /// Stable id such as `gate_starved` or `provider_congested`.
    pub id: String,
    pub severity: IssueSeverity,
    /// `gate`, `agents`, `planner`, `workers` or `provider`.
    pub subsystem: &'static str,
    /// The root cause in one phrase, such as "no eligible worker is online".
    pub cause: String,
    pub title: String,
    pub detail: String,
    /// The earliest timestamp the evidence rests on, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    /// Machine-readable facts, such as `queued=3` or `active_attempts=0`.
    pub evidence: Vec<String>,
    pub links: Vec<Link>,
    /// The safe automatic and/or owner-confirmed remediation, when one is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<Remediation>,
}

impl HealthIssue {
    /// Whether this issue is about the machine as a whole (its workers or provider accounts), not
    /// what the project's own run does.
    #[must_use]
    pub fn machine_wide(&self) -> bool {
        matches!(self.subsystem, "provider" | "workers")
    }

    /// A one-line remediation summary for the CLI, digest and attention list, if any.
    #[must_use]
    pub fn remediation_line(&self) -> Option<String> {
        let r = self.remediation.as_ref()?;
        let mut parts = Vec::new();
        if let Some(auto) = &r.automatic {
            parts.push(format!("automatic: {auto}"));
        }
        if let Some(owner) = &r.owner {
            parts.push(format!("owner: {owner}"));
        }
        (!parts.is_empty()).then(|| format!("[{}] {}", r.id, parts.join("; ")))
    }
}

/// The derived health snapshot of a run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RunHealth {
    pub overall: HealthOverall,
    pub issues: Vec<HealthIssue>,
    pub gate: GateStats,
    pub agents: AgentStats,
    pub work: WorkStats,
}

impl HealthOverall {
    /// The worst severity among `issues`, or `Ok` when there are none.
    #[must_use]
    pub fn of<'a>(issues: impl IntoIterator<Item = &'a HealthIssue>) -> Self {
        issues
            .into_iter()
            .map(|i| match i.severity {
                IssueSeverity::Constrained => Self::Constrained,
                IssueSeverity::Warn => Self::Warn,
                IssueSeverity::Bad => Self::Bad,
            })
            .max()
            .unwrap_or_default()
    }

    /// Whether nothing at warning level or worse is wrong (capacity constraints are not faults).
    #[must_use]
    pub fn is_healthy(self) -> bool {
        self <= Self::Constrained
    }
}

impl RunHealth {
    /// Whether nothing at warning level or worse is wrong (capacity constraints are not faults).
    #[must_use]
    pub fn healthy(&self) -> bool {
        self.overall.is_healthy()
    }

    /// The issue with this stable id, if it is active.
    #[must_use]
    pub fn issue(&self, id: &str) -> Option<&HealthIssue> {
        self.issues.iter().find(|i| i.id == id)
    }
}

/// A short human duration such as `45s`, `12m05s` or `2h10m`.
#[must_use]
pub fn how_long_ms(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

pub(super) fn sample_list(sample: &[String], max: usize) -> String {
    let mut out = sample.iter().take(max).cloned().collect::<Vec<_>>().join(", ");
    if sample.len() > max {
        out.push_str(&format!(", and {} more", sample.len() - max));
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) fn health_issue(
    id: &str,
    severity: IssueSeverity,
    subsystem: &'static str,
    cause: &str,
    title: impl Into<String>,
    detail: impl Into<String>,
    since_ms: Option<i64>,
    evidence: Vec<String>,
    link: Option<(&'static str, &str)>,
    remediation: Option<Remediation>,
) -> HealthIssue {
    HealthIssue {
        id: id.to_owned(),
        severity,
        subsystem,
        cause: cause.to_owned(),
        title: title.into(),
        detail: detail.into(),
        since_ms,
        evidence,
        links: link.map(|(label, href)| vec![Link { label, href: href.to_owned() }]).unwrap_or_default(),
        remediation,
    }
}
