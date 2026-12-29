//! What a writer is told whose work fails a check at `finish`.

use super::on_base::OnBase;
use super::outcome::Stop;
use super::which::Step;
use crate::run::repo::short_commit;

/// The end of a preflight whose `step` failed on `sha` with `log`, and does `on_base` what it says there.
pub(super) fn told(step: &Step, on_base: OnBase, log: &str, (sha, base): (&str, &str)) -> Stop {
    let name = &step.job.name;
    let short = short_commit(sha);
    let differs = on_base == OnBase::Differs;
    let detail = if differs { format!("check `{name}` fails on main too") } else { format!("check `{name}` failed") };
    let what_now = if differs { part_may_be_yours(base) } else { yours(step, on_base, base) };
    let error = format!(
        "Error: the pre-gate check `{name}` failed on the committed tree of {short} (no gate entry was \
         created; the task is still yours):\n{log}\n{what_now}"
    );
    Stop::Failed { detail, error }
}

/// Main fails it as well, but says something else.
fn part_may_be_yours(base: &str) -> String {
    format!(
        "It fails on {} too, the commit of main your branch started from, but in another way: \
         part of this may be yours. Repair what comes from your own change, and what your task \
         asks for. The rest is not your fault and no reason to hand the task back: call `finish` \
         again, and your work goes to the gate, which waits until main is repaired.",
        short_commit(base)
    )
}

/// Main passes it, or nobody could say what main does.
fn yours(step: &Step, on_base: OnBase, base: &str) -> String {
    let passes = if on_base == OnBase::Passed {
        format!(
            "The same check passes on {}, the commit of main your branch started from, so your \
             own change breaks it. ",
            short_commit(base)
        )
    } else {
        String::new()
    };
    let broken = if step.is_done_test {
        " If the test itself cannot pass, whatever you build (it asks for a file or an option \
         nobody wants, or is no valid command), do not try on: `finish` with the outcome \
         `blocked` and say what is wrong with it."
    } else {
        ""
    };
    format!("{passes}Fix the failure, then call `finish` again.{broken}")
}
