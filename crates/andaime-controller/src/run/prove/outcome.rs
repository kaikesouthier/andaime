//! Whether an outcome can be used as it is written: its words, and what it needs of the others.

use andaime_store::OutcomeData;
use std::collections::{BTreeMap, HashSet};

/// The most steps of one outcome.
const MAX_STEPS: usize = 12;

/// Whether `id` can name an outcome: it is part of exec ids and addresses.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    (1..=24).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Whether an outcome's words can be used.
///
/// # Errors
/// What is wrong with them.
pub fn check_words(data: &OutcomeData) -> Result<(), String> {
    let line = |what: &str, text: &str, max: usize| {
        let n = text.trim().chars().count();
        if n == 0 || n > max || text.chars().any(char::is_control) {
            return Err(format!("{what} must be one line of 1 to {max} characters"));
        }
        Ok(())
    };
    line("`says`", &data.says, 160)?;
    if !["journey", "list", "guard", "measure", "approval"].contains(&data.kind.as_str()) {
        return Err(format!("`kind` must be journey, list, guard, measure or approval, not {:?}", data.kind));
    }
    if data.steps.is_empty() || data.steps.len() > MAX_STEPS {
        return Err(format!("an outcome has 1 to {MAX_STEPS} steps, not {}", data.steps.len()));
    }
    for (i, step) in data.steps.iter().enumerate() {
        line(&format!("step {}", i + 1), &step.says, 200)?;
        if step.names.len() > 40 || step.names.iter().any(|n| n.chars().count() > 300) {
            return Err(format!("step {} names too much", i + 1));
        }
    }
    Ok(())
}

/// What an outcome needs of another: that one's id, and how many of its first steps where not all of
/// it has to work. Written `A2`, or `A2:3` for the first three steps.
pub(crate) fn needed(need: &str) -> (&str, Option<u32>) {
    match need.split_once(':').map(|(id, steps)| (id, steps.parse())) {
        Some((id, Ok(steps))) if steps > 0 => (id, Some(steps)),
        _ => (need, None),
    }
}

/// What is wrong with the outcome `id` beside the others of its project. `all`: every outcome by its
/// id, this one too. Whoever makes or changes an outcome asks this.
pub(crate) fn unfit(id: &str, data: &OutcomeData, all: &BTreeMap<&str, &OutcomeData>) -> Vec<String> {
    let mut wrong = Vec::new();
    if !valid_id(id) {
        wrong.push("an outcome's id is 1 to 24 letters, digits, `-` or `_`".to_owned());
    }
    wrong.extend(check_words(data).err());
    let known = |n: &String| needed(n).0 != id && all.contains_key(needed(n).0);
    if let Some(unknown) = data.all_needs().find(|n| !known(n)) {
        wrong.push(format!("it needs `{unknown}`, which is no other outcome of the project"));
    }
    if let Some(circle) = circle(id, data, all) {
        wrong.push(format!("it needs itself in the end: {}", circle.join(" needs ")));
    }
    wrong
}

/// A step of an outcome, the first being 1.
type Step<'a> = (&'a str, usize);

/// The way from `id` over what it needs back to `id`, if there is one. It is looked for step by step: an
/// outcome may stand on the first steps of one whose last step needs it.
fn circle(id: &str, data: &OutcomeData, all: &BTreeMap<&str, &OutcomeData>) -> Option<Vec<String>> {
    /// Whether `at` stands on itself: then `way` is how.
    fn walk<'a>(
        at: Step<'a>,
        of: &impl Fn(&str) -> Option<&'a OutcomeData>,
        way: &mut Vec<Step<'a>>,
        seen: &mut HashSet<Step<'a>>,
    ) -> bool {
        if let Some(from) = way.iter().position(|step| *step == at) {
            way.drain(..from);
            way.push(at);
            return true;
        }
        let Some(data) = of(at.0).filter(|_| seen.insert(at)) else { return false };
        way.push(at);
        let own = data.steps.get(at.1.saturating_sub(1)).map_or(&[][..], |step| &step.needs);
        let whole = if at.1 <= 1 { &data.needs[..] } else { &[] };
        let others = whole.iter().chain(own).map(|need| {
            let (id, steps) = needed(need);
            let last = of(id).map_or(1, |o| o.steps.len().max(1));
            (id, steps.map_or(last, |n| last.min(n as usize)))
        });
        let before = (at.1 > 1).then(|| (at.0, at.1 - 1));
        if before.into_iter().chain(others).any(|next| walk(next, of, way, seen)) {
            return true;
        }
        way.pop();
        false
    }
    let of = |other: &str| if other == id { Some(data) } else { all.get(other).copied() };
    let mut way = Vec::new();
    if !walk((id, data.steps.len().max(1)), &of, &mut way, &mut HashSet::new()) {
        return None;
    }
    let mut ids: Vec<String> = way.into_iter().map(|(id, _)| id.to_owned()).collect();
    ids.dedup();
    // One that needs itself is said already, and a circle of others is said of them.
    let at = ids.iter().position(|other| other == id).filter(|_| ids.len() > 2)?;
    if at > 0 {
        ids.pop();
        ids.rotate_left(at);
        ids.push(id.to_owned());
    }
    Some(ids)
}
