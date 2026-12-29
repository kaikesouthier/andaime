//! The report as text for the terminal.

use super::report::{CLEAN_SHARE, Report};
use super::sample::Class;
use std::fmt::Write as _;
use std::path::Path;

/// The report as text for the terminal.
pub(crate) fn summary(report: &Report, out: &Path) -> String {
    let models: usize = report.providers.iter().map(|p| p.models.len()).sum();
    let mut s = format!(
        "Bench: {} provider(s), {models} model(s), {} requests in {:.0} s. Report: {}",
        report.providers.len(),
        report.requests,
        report.seconds,
        out.display()
    );
    if let Some(why) = &report.stopped_early {
        let _ = write!(s, "\nStopped early: {why}.");
    }
    let secs = |ms: f64| format!("{:.2} s", ms / 1000.0);
    for p in &report.providers {
        let _ = write!(s, "\n\n{} (account {}, {})", p.provider, p.account, p.host);
        for m in &p.models {
            let _ = write!(s, "\n  {}", m.model);
            if let Some(speed) = &m.speed {
                let ttft = speed.ttft_ms.map_or("-".into(), |d| format!("p50 {}, p95 {}", secs(d.p50), secs(d.p95)));
                let rate = speed.tokens_per_sec.map_or("-".into(), |d| format!("{:.1} tok/s p50", d.p50));
                let _ = write!(s, "\n    speed        first token {ttft} · {rate} ({} samples)", speed.samples);
            }
            if !m.rate.is_empty() {
                let steps: Vec<String> = m
                    .rate
                    .iter()
                    .map(|r| {
                        if r.limited_share < CLEAN_SHARE {
                            format!("{}/s ok", r.offered_rps)
                        } else {
                            format!("{}/s {:.0}% 429", r.offered_rps, r.limited_share * 100.0)
                        }
                    })
                    .collect();
                let sustained = m.sustained_rps.map_or("none clean".into(), |r| format!("sustains {r}/s"));
                let accepted = m.max_accepted_rps.map_or(String::new(), |r| format!(", accepted at most {r:.2}/s"));
                let _ = write!(s, "\n    rate         {} → {sustained}{accepted}", steps.join(" · "));
            }
            if !m.concurrency.is_empty() {
                let steps: Vec<String> = m
                    .concurrency
                    .iter()
                    .map(|r| {
                        let how = if r.failed_share < CLEAN_SHARE {
                            "ok".to_owned()
                        } else {
                            format!("{:.0}% failed", r.failed_share * 100.0)
                        };
                        format!("{} {how} (peak {})", r.level, r.peak_in_flight)
                    })
                    .collect();
                let clean = m.max_clean_concurrency.map_or("none clean".into(), |c| format!("{c} clean"));
                let _ = write!(s, "\n    concurrency  {} → {clean}", steps.join(" · "));
            }
            if let Some(r) = &m.retry {
                let line = match (r.retry_after_ms, &r.note) {
                    (Some(ms), note) => {
                        let probe = |c: Option<Class>| c.map_or("not sent", Class::name);
                        let mut line = format!(
                            "429 said wait {}; at half of it: {}; after it: {}",
                            secs(ms),
                            probe(r.early),
                            probe(r.honored)
                        );
                        if let Some(note) = note {
                            let _ = write!(line, " ({note})");
                        }
                        line
                    }
                    (None, Some(note)) => note.clone(),
                    (None, None) => "-".to_owned(),
                };
                let _ = write!(s, "\n    retry-after  {line}");
            }
            let replies: Vec<String> = m.replies.iter().map(|(c, n)| format!("{} {n}", c.name())).collect();
            let _ = write!(s, "\n    replies      {}: {}", m.requests, replies.join(" · "));
        }
        let l = &p.limiter;
        let cut = l.last_cut.map_or(String::new(), |c| format!(", last cut {:.2}→{:.2}/s", c.from_rps, c.to_rps));
        let _ = write!(s, "\n  limiter: {:.2}/s now (max {}), {} × 429{cut}", l.rps, l.max_rps, l.rate_limited);
    }
    s
}
