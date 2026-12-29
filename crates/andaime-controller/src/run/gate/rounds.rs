//! What the auditor said of a task before, and how it is kept.
//!
//! Every audit is a session of its own and remembers nothing. So the points a task came back with
//! are read from the reasons its gate entries ended with, and handed to the next auditor: it asks
//! whether they are mended, and a task gets nearer to main with each round instead of hearing
//! something new each time.

use crate::run::RunCtx;
use andaime_store::{GateCheck, StoreError};
use std::fmt::Write as _;

/// How a reason starts that lists what the auditor asks for.
const AUDIT: &str = "The audit sent it back:";
/// How a point starts that asks for nothing.
const REMARK: &str = "A remark, no reason to send it back: ";
/// How it goes on with what the checks found after that was told.
const LATE: &str = "\n\nIts checks ran on after that, and one failed too:\n";
/// The name of the audit among an attempt's checks.
pub(super) const CHECK: &str = "audit";
/// The folder with what the machine lays for an agent. It belongs in no commit.
const OWN: &str = ".andaime/";
/// The most of one point that the next auditor reads, in characters.
const POINT_CHARS: usize = 600;

/// What an auditor said, a line for each point: the reasons first, then the remarks.
pub(super) fn listed(reasons: &[String], remarks: &[String]) -> String {
    let remarks = remarks.iter().map(|r| format!("- {REMARK}{r}"));
    reasons.iter().map(|r| format!("- {r}")).chain(remarks).collect::<Vec<_>>().join("\n")
}

/// The reason a task goes back with, out of what is [`listed`].
pub(super) fn reason(list: &str) -> String {
    format!("{AUDIT}\n{list}")
}

/// What is added to such a reason when a check fails after it was told.
pub(super) fn late(found: &str) -> String {
    format!("{LATE}{found}")
}

/// The points in the reason of an entry that came back. A check that failed beside the audit is
/// told before them, or after them if it was [`late`]. One about [`OWN`] can never be mended and is left out: 130 pieces
/// of work went back in 90 minutes, round after round, because auditors wanted these files restored.
fn points(reason: &str) -> Vec<String> {
    let Some((_, list)) = reason.rsplit_once(&format!("{AUDIT}\n- ")) else { return Vec::new() };
    let list = list.split_once(LATE).map_or(list, |(list, _)| list);
    let asks = |p: &&str| !p.starts_with(REMARK.trim_end()) && !p.contains(OWN);
    list.split("\n- ").map(str::trim).filter(asks).map(str::to_owned).collect()
}

/// What earlier audits of the task asked for, by round, the newest last. `entry`: the one that is
/// audited now.
pub(super) async fn before(ctx: &RunCtx, task: &str, entry: i64) -> Result<Vec<Vec<String>>, StoreError> {
    let reasons = ctx.store.gate_reasons_before(task, entry).await?;
    Ok(reasons.iter().map(|r| points(r)).filter(|p| !p.is_empty()).collect())
}

/// `rounds` for the next auditor, in at most `max` characters or so: the oldest are left out first,
/// and the newest is always there.
pub(super) fn told(rounds: &[Vec<String>], max: usize) -> String {
    let mut texts: Vec<String> = Vec::new();
    let mut room = max;
    for (n, points) in rounds.iter().enumerate().rev() {
        let mut text = format!("### Round {}\n\n", n + 1);
        for point in points {
            let start: String = point.chars().take(POINT_CHARS).collect();
            let _ = writeln!(text, "- {start}{}", if start.len() < point.len() { " …" } else { "" });
        }
        let length = text.chars().count();
        if length > room && !texts.is_empty() {
            texts.push(format!("Rounds before round {} are left out.\n", n + 2));
            break;
        }
        room = room.saturating_sub(length);
        texts.push(text);
    }
    texts.reverse();
    texts.join("\n")
}

/// What the auditor of work that came back is asked. It stands at the end of the packet, for it takes
/// the place of what an auditor asks the first time.
pub(super) fn question(rounds: usize) -> String {
    let often = if rounds == 1 { "once".to_owned() } else { format!("{rounds} times") };
    format!(
        "## Your question\n\nAudits sent this work back {often} already, so your question is a smaller one. Send it \
         back only if\n\n- a point under \"What earlier audits asked for\" is not mended: name it, and say what is \
         missing; or\n- the change does harm: a hole in the security, data that is lost, something that worked and is \
         broken now.\n\nA point can be wrong, or ask for what is not there. Where the builder's report says so and names what it \
         looked at, look there yourself; `web_fetch` opens a page of the web. If it is right, that point is settled: say so in \
         `remarks`, and do not ask \
         for it again. If it is not, name the place that shows it. Something made up to satisfy a point, such as a \
         source that does not say what it is named for, is harm.\n\nDo not ask for the opposite of an earlier \
         point without saying why that point was wrong. \
         Whatever else you find goes into `remarks`: its builder reads it, and it holds nothing up.\n\n"
    )
}

/// What the auditor remarked about work it approved, for the reason of work that comes back all the
/// same: a check failed, or it does not fit with others. Empty if it remarked nothing.
pub(super) fn remarks(checks: &[GateCheck]) -> String {
    let approved = checks.iter().find(|c| c.name == CHECK && c.state == "pass");
    match approved.and_then(|c| c.detail.split_once('\n')) {
        Some((_, list)) => format!("\n\nThe audit approved it. What it said beside that:\n{list}"),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(points: &[&str]) -> Vec<String> {
        points.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn the_points_of_a_reason_are_read_back_without_the_remarks() {
        let said = reason(&listed(&all(&["The key is logged.", "No test\nof it."]), &all(&["The name is odd."])));
        assert!(said.starts_with("The audit sent it back:\n- The key is logged.\n- No test"), "{said}");
        assert!(said.ends_with("\n- A remark, no reason to send it back: The name is odd."), "{said}");
        let wanted = all(&["The key is logged.", "No test\nof it."]);
        assert_eq!(points(&said), wanted);
        assert_eq!(points(&format!("`ci` failed:\n- 3 tests\n\n{said}")), wanted, "a check failed beside it");
        assert_eq!(points(&(said + &late("`ci` failed:\n- 3 tests"))), wanted, "a check failed after it");
        assert!(points("`ci` failed:\n- 3 tests").is_empty(), "no audit sent that back");
        let own = "The change deletes `.andaime/notes.md` entirely (1017 lines). Restore it.";
        assert_eq!(points(&reason(&listed(&all(&["The key is logged.", own]), &[]))), all(&["The key is logged."]));
    }

    /// Seen live: three auditors in a row wanted sources for a table that no page has. In the fourth round its
    /// builder began to name pages that do not say what they were named for.
    #[test]
    fn a_point_that_was_wrong_can_be_settled() {
        let asked = question(2);
        for part in ["A point can be wrong", "look there yourself", "do not ask for it again", "is harm"] {
            assert!(asked.contains(part), "{part}: {asked}");
        }
    }

    #[test]
    fn earlier_rounds_are_told_the_newest_last_and_the_oldest_give_way() {
        let rounds = [all(&["one"]), all(&["two"]), all(&["three", &"x".repeat(2 * POINT_CHARS)])];
        let whole = told(&rounds, 10_000);
        let at = |part: &str| whole.find(part).unwrap_or_else(|| panic!("{part} is missing from {whole}"));
        assert!(at("### Round 1\n\n- one") < at("### Round 2\n\n- two") && at("- two") < at("### Round 3\n\n- three"));
        assert!(whole.contains("x …") && whole.chars().count() < 2 * POINT_CHARS, "a long point is cut");
        let cut = told(&rounds, 0);
        assert!(cut.starts_with("Rounds before round 3 are left out.") && cut.contains("- three"), "{cut}");
        assert_eq!(told(&[], 100), "");
    }

    #[test]
    fn remarks_beside_an_approval_reach_the_builder_when_the_work_comes_back() {
        let check = |state: &str, detail: String| {
            [GateCheck { name: CHECK.into(), state: state.into(), detail, ..GateCheck::default() }]
        };
        let list = listed(&[], &all(&["The name is odd."]));
        assert!(remarks(&check("pass", format!("approved change 12\n{list}"))).ends_with(&list));
        assert_eq!(remarks(&check("pass", "approved change 12".into())), "");
        assert_eq!(remarks(&check("fail", format!("- a\n{list}"))), "", "a reason has them already");
    }
}
