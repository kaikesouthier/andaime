//! `andaime status`: the run in a few lines of plain text.

use crate::status_view::{HealthIssueView, HealthView, RemediationView, RoleUsageView, RunView, SpendView, StatusView};
use andaime_controller::run::budget::low_balance_title;
use std::collections::BTreeMap;

/// A token count to a tenth of its largest unit: `949`, `1.0k`, `182.0k`, `41.2M`, `1.3B`.
fn tokens(n: u64) -> String {
    for (unit, suffix) in [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "k")] {
        // Rounded to a tenth of the unit; the largest unit it reaches one of.
        let tenths = n.saturating_add(unit / 20) / (unit / 10);
        if tenths >= 10 {
            return format!("{}.{}{suffix}", tenths / 10, tenths % 10);
        }
    }
    n.to_string()
}

/// `cached` as a whole percentage of `input`; `-` when there was no input.
fn cached_pct(cached: u64, input: u64) -> String {
    if input == 0 {
        return "-".to_owned();
    }
    let pct = (u128::from(cached.min(input)) * 100 + u128::from(input) / 2) / u128::from(input);
    format!("{pct}%")
}

/// The usage table of `andaime status`: one line per role, then their total when there are
/// several. Dollars count only the providers with prices: `-` when none of them has any.
fn usage_table(rows: &[RoleUsageView]) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("\nUsage:  today (UTC), by role");
    let _ = write!(
        out,
        "\n  {:<12} {:>8} {:>8} {:>6} {:>8} {:>8}",
        "role", "requests", "input", "cached", "output", "dollars"
    );
    for r in rows {
        usage_line(&mut out, r);
    }
    if rows.len() > 1 {
        let sum = |f: fn(&RoleUsageView) -> u64| rows.iter().map(f).fold(0u64, u64::saturating_add);
        let total = RoleUsageView {
            role: "total".to_owned(),
            requests: sum(|r| r.requests),
            input: sum(|r| r.input),
            cached: sum(|r| r.cached),
            output: sum(|r| r.output),
            dollars: rows.iter().filter_map(|r| r.dollars).reduce(|a, b| a + b),
        };
        usage_line(&mut out, &total);
    }
    out
}

fn usage_line(out: &mut String, r: &RoleUsageView) {
    use std::fmt::Write as _;
    let dollars = r.dollars.map_or_else(|| "-".to_owned(), |d| format!("${d:.2}"));
    let _ = write!(
        out,
        "\n  {:<12} {:>8} {:>8} {:>6} {:>8} {dollars:>8}",
        plain(&r.role),
        r.requests,
        tokens(r.input),
        cached_pct(r.cached, r.input),
        tokens(r.output)
    );
}

/// Text from the controller as one line of plain text: line breaks become spaces and other
/// control characters are left out. Task titles come from a model that reads the repository;
/// printed raw, an escape sequence could clear the screen or retitle the window, and a line
/// break could print a line that looks like the controller's own.
pub(super) fn plain(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// `3 running, 1 gate, 4 waiting`: the known states in a fixed order, then any others.
fn by_state(counts: &BTreeMap<String, u32>, order: &[&str]) -> String {
    let known = order.iter().filter_map(|s| counts.get(*s).map(|n| (*s, *n)));
    let others = counts.iter().filter(|(s, _)| !order.contains(&s.as_str())).map(|(s, n)| (s.as_str(), *n));
    let parts: Vec<String> = known
        .chain(others)
        .filter(|(_, n)| *n > 0)
        .map(|(s, n)| format!("{n} {}", plain(&s.replace('_', " "))))
        .collect();
    if parts.is_empty() { "none".to_owned() } else { parts.join(", ") }
}

/// The current Unix time in milliseconds, for an older controller that sent `since` without
/// `age_ms`.
fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// A waiting time as `45s`, `12m05s`, `2h10m` or `3d4h`.
fn fmt_wait(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

/// The status's first line: the run's phase while it runs, its end once it is done
/// (`Project linkshort, run 2: done at 21:02 UTC, main 1a2b3c4, 17 tests passed`). A stalled
/// gate or a bad health snapshot is named instead of a plain `running`.
fn run_line(project: &str, run: &RunView, health: &HealthView) -> String {
    use std::fmt::Write as _;
    let head = format!("Project {}, run {}", plain(project), run.id);
    let Some(at) = run.done_at else {
        let state = if run.paused {
            "PAUSED".to_owned()
        } else if health.gate.stalled {
            "stalled on the merge gate".to_owned()
        } else if health.overall == "bad" {
            "not healthy".to_owned()
        } else {
            "running".to_owned()
        };
        return format!("{head}: phase {}, {state}", plain(&run.phase));
    };
    let minutes = at.div_euclid(60_000).rem_euclid(24 * 60);
    let mut line = format!("{head}: done at {:02}:{:02} UTC", minutes / 60, minutes % 60);
    if let Some(commit) = run.done_commit.as_deref().map(plain) {
        let _ = write!(line, ", main {}", commit.get(..7).unwrap_or(&commit));
    }
    // The overseer's summary may run long: its first line, cut.
    let summary = run.done_summary.as_deref().and_then(|s| s.lines().find(|l| !l.trim().is_empty()));
    if let Some(summary) = summary {
        let summary: String = plain(summary.trim()).chars().take(120).collect();
        let _ = write!(line, ", {summary}");
    }
    line
}

/// The gate: how full it is and what it did lately, then a line for each task in it.
fn gate_lines(out: &mut String, s: &StatusView) {
    use std::fmt::Write as _;
    let gs = &s.health.gate;
    let effective_cap = if gs.cap_effective == 0 { gs.cap } else { gs.cap_effective };
    if s.gate.is_empty() {
        out.push_str("\nGate:   empty");
    } else {
        let _ = write!(out, "\nGate:   {} in line", s.gate.len());
    }
    // An older controller tells no more.
    if gs.cap > 0 {
        let lately = format!(
            "today {} merged, {} sent back; last 15m: {} merged, {} sent back, {} superseded",
            gs.merged_today, gs.sent_back_today, gs.merges_15m, gs.send_backs_15m, gs.supersedes_15m
        );
        if s.gate.is_empty() {
            let _ = write!(out, " (0 of {effective_cap} attempts active; {lately})");
        } else {
            let cap_note = if gs.cap_effective > 0 && gs.cap_effective != gs.cap {
                format!(" (configured {})", gs.cap)
            } else {
                String::new()
            };
            let _ = write!(
                out,
                " ({} queued, {} checking; {} of {effective_cap} attempts active{cap_note}; oldest wait {}; {lately})",
                gs.queued,
                gs.checking,
                gs.active_attempts,
                fmt_wait(gs.oldest_wait_ms),
            );
        }
    }
    for g in &s.gate {
        let age = g.age_ms.unwrap_or_else(|| now_unix_ms().saturating_sub(g.since).max(0));
        let _ =
            write!(out, "\n  {:<8} {:<9} {:<8} {}", plain(&g.task), plain(&g.state), fmt_wait(age), plain(&g.title));
    }
}

/// The health: what is wrong, and how many agents and open tasks there are. Nothing from a
/// controller that does not tell it.
fn health_lines(out: &mut String, health: &HealthView) {
    use std::fmt::Write as _;
    if health.overall.is_empty() && health.issues.is_empty() {
        return;
    }
    if health.issues.is_empty() {
        out.push_str("\nHealth: ok");
    } else {
        let overall = if health.overall.is_empty() { "warn".to_owned() } else { plain(&health.overall) };
        let _ = write!(
            out,
            "\nHealth: {overall} ({} issue{})",
            health.issues.len(),
            if health.issues.len() == 1 { "" } else { "s" }
        );
        for i in &health.issues {
            let _ = write!(out, "\n  [{}] {}: {}", plain(&i.severity), plain(&i.title), plain(&i.detail));
            if !i.cause.is_empty() {
                let _ = write!(out, " (cause: {})", plain(&i.cause));
            }
            if let Some(line) = i.remediation.as_ref().and_then(RemediationView::line) {
                let _ = write!(out, " — {line}");
            }
        }
    }
    let a = &health.agents;
    let w = &health.work;
    if a.total > 0 || w.open_tasks > 0 {
        let _ = write!(
            out,
            "\n  agents: {} total, {} idle, {} stopped, {} stale working, {} idle with a task, {} orphaned running \
             tasks, {} ghost working; open work: {} ({} ready, {} running, {} in gate, {} sent back)",
            a.total,
            a.idle,
            a.stopped,
            a.stale_working,
            a.idle_with_task,
            a.orphaned_running,
            a.ghost_working,
            w.open_tasks,
            w.ready,
            w.running,
            w.gate,
            w.sent_back
        );
    }
}

/// The warning line of an issue; louder the worse it is.
fn issue_warning(i: &HealthIssueView) -> String {
    use std::fmt::Write as _;
    let mut line = format!("{}: {}", plain(&i.title), plain(&i.detail));
    if let Some(remedy) = i.remediation.as_ref().and_then(RemediationView::line) {
        let _ = write!(line, ". Remedy — {remedy}");
    }
    match i.severity.as_str() {
        "bad" => format!("WARNING: {line}"),
        "warn" => format!("warning: {line}"),
        _ => format!("note: {line}"),
    }
}

/// What a paid provider cost today, and in `warnings` what is to be said of that.
fn spend_line(out: &mut String, p: &SpendView, warnings: &mut Vec<String>) {
    use std::fmt::Write as _;
    let balance = p.balance.map_or_else(String::new, |b| format!("; account balance ${b:.2} (shared)"));
    let provider = plain(&p.provider);
    let _ = write!(
        out,
        "\nSpend:  {provider} ${:.2} today (target ${:.2}, cap ${:.2}){balance}",
        p.dollars, p.target, p.cap
    );
    if let (Some(b), Some(floor)) = (p.balance, p.balance_floor)
        && b < floor
    {
        warnings.push(format!(
            "warning: {} (${b:.2} at the last check; the account is shared with other users).",
            low_balance_title(&provider, floor)
        ));
    }
    match p.state.as_str() {
        "capped" => warnings.push(format!(
            "WARNING: {provider} reached its ${:.2} daily cap. It is skipped until the next UTC day while roles \
             use their other pool routes; with no route left, masters use the bulk provider, watchdogs use \
             rules only, and the overseer waits.",
            p.cap
        )),
        "warn" => warnings.push(format!(
            "warning: {provider} spent ${:.2} today, past its ${:.2} target (cap ${:.2}).",
            p.dollars, p.target, p.cap
        )),
        _ => {}
    }
}

/// What `andaime status` prints. Today's usage per role follows the spend, when there was any.
/// Past a paid provider's daily target a warning line comes last; at its cap, a louder one. The
/// account balance is shown as the account's, shared with other users, never as Andaime's spend;
/// below its floor a warning line comes last too.
pub(super) fn status_text(s: &StatusView) -> String {
    use std::fmt::Write as _;
    let Some(run) = s.run.as_ref().filter(|_| s.configured) else {
        return format!("Project {}: no run is configured.", plain(&s.project));
    };
    let mut out = run_line(&s.project, run, &s.health);
    let tasks = by_state(&s.tasks, &["running", "ready", "gate", "sent_back", "paused", "waiting", "merged"]);
    let agents = by_state(&s.agents, &["thinking", "tool", "queued", "paused", "idle", "stopped"]);
    let _ = write!(out, "\nTasks:  {tasks}\nAgents: {agents}");
    gate_lines(&mut out, s);
    health_lines(&mut out, &s.health);
    if s.spend.is_empty() {
        out.push_str("\nSpend:  no paid provider");
    }
    let mut warnings: Vec<String> = s.health.issues.iter().filter(|i| !i.title.is_empty()).map(issue_warning).collect();
    for p in &s.spend {
        spend_line(&mut out, p, &mut warnings);
    }
    if !s.usage_by_role.is_empty() {
        out.push_str(&usage_table(&s.usage_by_role));
    }
    for w in warnings {
        let _ = write!(out, "\n{w}");
    }
    out
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
