//! Which part of a page `web_fetch` and `browse` return. A page has 80,000 characters on average,
//! as much as some agents can remember in all, so a call gets a part of it that fits beside the
//! work, and can say which: the one after the last, or the one where some words stand.

use crate::OutputLimits;
use andaime_web::content::{lead_to, places};
use serde_json::{Value, json};

/// The least a call may ask for, in bytes: the header and one paragraph.
const LEAST: usize = 2_000;
/// The most other places named where the words stand too.
const NAMED: usize = 8;

/// The part a call asks for.
#[derive(Clone, Debug, Default)]
pub(super) struct Part {
    pub(super) find: Option<String>,
    pub(super) offset: Option<usize>,
    pub(super) limit: Option<usize>,
}

impl Part {
    /// The most bytes the answer may have.
    pub(super) fn most(&self, limits: &OutputLimits) -> usize {
        match self.limit {
            Some(limit) => limit.max(LEAST).min(limits.asked()),
            None => limits.usual(),
        }
    }

    /// The character of `text` the part starts at, and what to say of the words looked for.
    ///
    /// # Errors
    /// Why `text` has no such part, for the model.
    pub(super) fn start(&self, text: &str) -> Result<(usize, Option<String>), String> {
        let from = self.offset.unwrap_or(0);
        let total = text.chars().count();
        if from > 0 && from >= total {
            return Err(format!("`offset` {from} is past the end of the page, whose text has {total} characters"));
        }
        let Some(words) = self.find.as_deref().map(str::trim).filter(|w| !w.is_empty()) else {
            return Ok((from, None));
        };
        let all = places(text, words);
        let Some(first) = all.iter().copied().find(|place| *place >= from) else {
            return Err(if all.is_empty() {
                format!(
                    "`{words}` is nowhere in the page's text, which has {total} characters: look for fewer or other \
                     words, or read it from the start"
                )
            } else {
                format!("`{words}` is not after `offset` {from}, only at {}", list(&all))
            });
        };
        let others: Vec<usize> = all.into_iter().filter(|place| *place != first).collect();
        let also = if others.is_empty() { String::new() } else { format!("; also at {}", list(&others)) };
        Ok((lead_to(text, first).max(from), Some(format!("`{words}` at character {first}{also}"))))
    }
}

/// The first of `places`, and how many more there are.
fn list(places: &[usize]) -> String {
    let named: Vec<String> = places.iter().take(NAMED).map(ToString::to_string).collect();
    match places.len() - named.len() {
        0 => named.join(", "),
        more => format!("{} and {more} more", named.join(", ")),
    }
}

/// The parameters of a tool that takes a [`Part`], put into its `properties`.
pub(super) fn describe(properties: &mut Value) {
    let Some(properties) = properties.as_object_mut() else { return };
    let ours = [
        ("find", json!({"type": "string"})),
        ("offset", json!({"type": "integer"})),
        ("limit", json!({"type": "integer", "description": "Characters, at most 30000"})),
    ];
    properties.extend(ours.map(|(name, schema)| (name.to_owned(), schema)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(find: Option<&str>, offset: Option<usize>, limit: Option<usize>) -> Part {
        Part { find: find.map(str::to_owned), offset, limit }
    }

    #[test]
    fn a_call_gets_the_usual_size_unless_it_asks_for_more() {
        let limits = OutputLimits::default();
        assert_eq!(part(None, None, None).most(&limits), 12_000);
        assert_eq!(part(None, None, Some(20_000)).most(&limits), 20_000);
        assert_eq!(part(None, None, Some(900_000)).most(&limits), 30_000);
        assert_eq!(part(None, None, Some(1)).most(&limits), LEAST);
    }

    #[test]
    fn a_part_starts_where_it_is_asked_to_or_says_why_not() {
        let text = format!("Contents: quotas\n{}\n# Quotas\nTen a day.\n", "filler line\n".repeat(200));
        let start = |find, offset| part(find, offset, None).start(&text);
        assert_eq!(start(None, None).unwrap(), (0, None));
        assert_eq!(start(None, Some(40)).unwrap(), (40, None));
        let second = text.find("Quotas\nTen").unwrap();
        let (from, said) = start(Some("quotas"), None).unwrap();
        assert_eq!((from, said.unwrap()), (0, format!("`quotas` at character 10; also at {second}")));
        let (from, _) = start(Some("quotas"), Some(20)).unwrap();
        assert!(from > 20 && from < second && second - from <= 300, "{from}");
        assert!(start(Some("prices"), None).unwrap_err().contains("nowhere in the page's text"));
        assert!(start(Some("contents"), Some(20)).unwrap_err().contains("only at 0"));
        assert!(start(None, Some(99_999)).unwrap_err().contains("past the end"));
        let (_, said) = part(Some("filler"), None, None).start(&text).unwrap();
        assert!(said.unwrap().ends_with("and 191 more"));
    }
}
