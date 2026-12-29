//! Sessions that only one agent ever had. A server that starts anew knows none of the sessions it handed out
//! before: a `look` with the cookie of one stands before the sign-in page.

use andaime_store::ShownLook;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// What a server hands out is at least this long; `test` and `tok-alice` are a project's own.
const HANDED_OUT: usize = 24;

/// The cookies of `how` that a server seems to have handed out, and that its commands do not put in place.
pub(super) fn handed_out(how: &Map<String, Value>) -> Vec<&str> {
    let commands: Vec<&str> = ["build", "start"].iter().filter_map(|key| how.get(*key)?.as_str()).collect();
    let cookies = how.get("cookies").and_then(Value::as_object).into_iter().flat_map(Map::values);
    let random = |v: &&str| {
        v.len() >= HANDED_OUT && v.contains(|c: char| c.is_ascii_digit()) && v.contains(|c: char| c.is_alphabetic())
    };
    cookies.filter_map(Value::as_str).filter(random).filter(|v| !commands.iter().any(|c| c.contains(v))).collect()
}

/// The handed out sessions in `looks` that nobody else gets in with: one that was turned away with it, or that
/// only one task ever had.
pub(super) fn dead(looks: &[ShownLook]) -> BTreeSet<&str> {
    let mut seen: BTreeMap<&str, (BTreeSet<Option<&str>>, bool)> = BTreeMap::new();
    for look in looks {
        for session in look.input.as_object().map(handed_out).unwrap_or_default() {
            let (by, turned_away) = seen.entry(session).or_default();
            by.insert(look.cwd.as_deref());
            *turned_away |= !look.turned_away.is_empty();
        }
    }
    seen.into_iter().filter(|(_, (by, turned_away))| *turned_away || by.len() < 2).map(|(session, _)| session).collect()
}
