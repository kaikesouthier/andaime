//! `docs/progress.json`: the few numbers a project is about, and how they went from landing to
//! landing.
//!
//! Git keeps all of it already: each landing that changed the file is a commit on main with the
//! file as it was. So nothing is stored a second time, and a restart loses nothing.

use super::form::{line, lines, object, reason, some, told, when};
use crate::git::Changed;
use serde::{Deserialize, Serialize};

/// The version of the form.
const VERSION: u32 = 1;
/// The most the file may hold.
pub(super) const MAX_BYTES: usize = 32 * 1024;
/// The landings its history goes back.
pub(super) const LANDINGS: usize = 200;
const MAX_NUMBERS: usize = 4;
const MAX_BARS: usize = 12;
const TITLE_CHARS: usize = 80;
const LABEL_CHARS: usize = 60;
const UNIT_CHARS: usize = 12;
const NOTE_CHARS: usize = 300;
/// The largest number and the largest count: up to here every whole number is exact.
const MOST: f64 = 9.0e15;

/// The file as its project writes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Form {
    #[serde(skip_serializing)]
    version: u32,
    pub title: String,
    /// When the numbers were measured: a day or a moment.
    pub measured: String,
    #[serde(default)]
    pub numbers: Vec<Number>,
    #[serde(default)]
    pub bars: Vec<Bar>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// A headline number.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Number {
    pub label: String,
    pub value: f64,
    /// The whole it is a part of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unit: String,
    /// Where it should get to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<f64>,
}

/// One kind of case: how many are right, wrong and not decided.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bar {
    pub label: String,
    #[serde(default)]
    pub good: u64,
    #[serde(default)]
    pub bad: u64,
    #[serde(default)]
    pub open: u64,
}

impl Form {
    /// Reads the file.
    ///
    /// # Errors
    /// It is not in the form: says why, for whoever writes it.
    pub fn read(bytes: &[u8], now: i64) -> Result<Self, String> {
        if bytes.len() > MAX_BYTES {
            return Err(too_long());
        }
        let text = std::str::from_utf8(bytes).map_err(|_| "it is no text in UTF-8".to_owned())?;
        let form: Self = serde_json::from_str(object(text.trim_start_matches('\u{feff}'))?)
            .map_err(|e| format!("{} (line {}, column {})", reason(&e), e.line(), e.column()))?;
        form.checked(now).map_err(|why| told(&why))
    }

    fn checked(mut self, now: i64) -> Result<Self, String> {
        if self.version != VERSION {
            return Err(format!("`version` is {}; only {VERSION} can be read", self.version));
        }
        self.title = some("title", line("title", &self.title, TITLE_CHARS)?)?;
        self.measured = self.measured.trim().to_owned();
        when("measured", &self.measured, now)?;
        self.note = lines("note", &self.note, NOTE_CHARS)?;
        if self.numbers.is_empty() && self.bars.is_empty() {
            return Err("it has neither `numbers` nor `bars`".into());
        }
        if self.numbers.len() > MAX_NUMBERS {
            return Err(format!("it has {} `numbers`; at most {MAX_NUMBERS} fit", self.numbers.len()));
        }
        if self.bars.len() > MAX_BARS {
            return Err(format!("it has {} `bars`; at most {MAX_BARS} fit", self.bars.len()));
        }
        for number in &mut self.numbers {
            number.label = some("label", line("label", &number.label, LABEL_CHARS)?)?;
            number.unit = line("unit", &number.unit, UNIT_CHARS)?;
            let all = [Some(number.value), number.of, number.target];
            if all.into_iter().flatten().any(|n| !n.is_finite() || n.abs() > MOST) {
                return Err(format!("a number of \"{}\" is too large", number.label));
            }
            if number.of.is_some_and(|of| of < 0.0) {
                return Err(format!("`of` of \"{}\" is below 0", number.label));
            }
        }
        for bar in &mut self.bars {
            bar.label = some("label", line("label", &bar.label, LABEL_CHARS)?)?;
            #[allow(clippy::cast_precision_loss)]
            if [bar.good, bar.bad, bar.open].into_iter().any(|n| n as f64 > MOST) {
                return Err(format!("a count of \"{}\" is too large", bar.label));
            }
        }
        let twice = |labels: Vec<&str>| {
            let again = |(at, label): (usize, &&str)| labels.iter().take(at).any(|l| l == label);
            labels.iter().enumerate().find(|one| again(*one)).map(|(_, label)| (*label).to_owned())
        };
        let twice = twice(self.numbers.iter().map(|n| n.label.as_str()).collect())
            .or_else(|| twice(self.bars.iter().map(|b| b.label.as_str()).collect()));
        match twice {
            Some(label) => Err(format!("two of them are called \"{label}\"")),
            None => Ok(self),
        }
    }
}

pub(super) fn too_long() -> String {
    format!("it holds more than {} KB", MAX_BYTES / 1024)
}

/// The change of main that brought something.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Landing {
    pub commit: String,
    pub at: i64,
    /// Its first line.
    pub title: String,
    /// The task it was, where it was one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
}

impl Landing {
    fn of(change: &Changed, now: i64) -> Self {
        // How the merge gate calls its merges: `Merge task/T-012: …`.
        let task = change.subject.strip_prefix("Merge task/").and_then(|rest| rest.split([':', ' ']).next());
        Self {
            commit: change.commit.clone(),
            at: change.at.min(now),
            title: told(&change.subject),
            task: task.filter(|id| !id.is_empty()).map(str::to_owned),
        }
    }
}

/// The numbers as they are now.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Present {
    #[serde(flatten)]
    pub form: Form,
    pub landing: Landing,
}

/// The headline numbers after one landing, in the order of the present ones: nothing for one that
/// was not there yet.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Point {
    pub at: i64,
    pub values: Vec<Option<f64>>,
}

/// The file on main cannot be read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Unread {
    pub why: String,
    /// The landing since which that is so.
    pub since: Landing,
}

/// What the page of a project shows of its numbers.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Progress {
    pub file: &'static str,
    /// The last ones that could be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub present: Option<Present>,
    /// The landings that could be read, the oldest first.
    pub history: Vec<Point>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<Unread>,
}

impl Progress {
    /// From the landings that changed the file, the newest first, each with what the file held
    /// after it: nothing where that was too much to read.
    pub(super) fn of(file: &'static str, changes: &[(Changed, Option<Vec<u8>>)], now: i64) -> Self {
        let mut read: Vec<(&Changed, Form)> = Vec::new();
        let mut unread: Option<Unread> = None;
        for (change, bytes) in changes.iter().rev() {
            if change.id.is_none() {
                // It was taken away, and came back later.
                unread = None;
                continue;
            }
            match bytes.as_deref().ok_or_else(too_long).and_then(|bytes| Form::read(bytes, now)) {
                Ok(form) => {
                    read.push((change, form));
                    unread = None;
                }
                Err(why) => match &mut unread {
                    Some(unread) => unread.why = why,
                    None => unread = Some(Unread { why, since: Landing::of(change, now) }),
                },
            }
        }
        let labels: Vec<String> =
            read.last().map(|(_, form)| form.numbers.iter().map(|n| n.label.clone()).collect()).unwrap_or_default();
        let point = |(change, form): &(&Changed, Form)| {
            let value = |label: &String| form.numbers.iter().find(|n| n.label == *label).map(|n| n.value);
            Point { at: change.at.min(now), values: labels.iter().map(value).collect() }
        };
        let history = read.iter().map(point).collect();
        let present = read.pop().map(|(change, form)| Present { form, landing: Landing::of(change, now) });
        Self { file, present, history, unread }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_300_000_000;

    fn read(text: &str) -> Result<Form, String> {
        Form::read(text.as_bytes(), NOW)
    }

    /// The least of the form, with `more` in it.
    fn with(more: &str) -> Result<Form, String> {
        read(&format!(r#"{{"version": 1, "title": "Cases", "measured": "2026-12-26"{more}}}"#))
    }

    #[test]
    fn the_whole_form_is_read() {
        let form = with(
            r#", "numbers": [{"label": "Cases", "value": 412, "of": 500, "target": 500}, {"label": "Right", "value": 93.4, "unit": "%"}],
               "bars": [{"label": "Routers", "good": 40, "bad": 2, "open": 5}, {"label": "Cameras", "good": 3}],
               "note": " Two kinds are new.\nThe rest is as before. ""#,
        )
        .unwrap();
        assert_eq!((form.numbers.len(), form.numbers[0].of, form.numbers[1].unit.as_str()), (2, Some(500.0), "%"));
        assert_eq!((form.bars[0].bad, form.bars[1].open), (2, 0));
        assert_eq!(form.note, "Two kinds are new.\nThe rest is as before.");
        assert!(
            read(&format!("\u{feff}{}", r#"{"version":1,"title":"a","measured":"2026-12-26","bars":[{"label":"b"}]}"#))
                .is_ok()
        );
    }

    #[test]
    fn what_is_not_in_the_form_is_refused_with_a_reason_a_person_understands() {
        let number = |n: &str| with(&format!(r#", "numbers": [{n}]"#));
        let many = |what: &str, n: usize| {
            let all: Vec<String> = (0..n).map(|i| format!(r#"{{"label": "{i}", "value": 1}}"#)).collect();
            with(&format!(r#", "{what}": [{}]"#, all.join(","))).unwrap_err()
        };
        for (found, says) in [
            (with(r#", "colour": "red""#).unwrap_err(), "unknown field `colour`, expected one of `version`, `title`"),
            (read("{}").unwrap_err(), "missing field `version`"),
            (read("").unwrap_err(), "it ends in the middle of a value"),
            (read("not json").unwrap_err(), "(line 1, column 2)"),
            (read(r#"{"version": 2, "title": "a", "measured": "2026-12-26"}"#).unwrap_err(), "`version` is 2; only 1"),
            (with("").unwrap_err(), "neither `numbers` nor `bars`"),
            (number(r#"{"label": "a", "value": "12"}"#).unwrap_err(), "the text \"12\", expected a number"),
            (number(r#"{"label": "a", "value": 1e999}"#).unwrap_err(), "number out of range"),
            (number(r#"{"label": "a", "value": 1e300}"#).unwrap_err(), "a number of \"a\" is too large"),
            (number(r#"{"label": "a", "value": null}"#).unwrap_err(), "expected a number"),
            (number(r#"{"label": " ", "value": 1}"#).unwrap_err(), "`label` is empty"),
            (number(r#"{"label": "a", "value": 1, "of": -1}"#).unwrap_err(), "`of` of \"a\" is below 0"),
            (number(r#"{"label": "a", "value": 1}, {"label": "a", "value": 2}"#).unwrap_err(), "are called \"a\""),
            (with(r#", "numbers": 5"#).unwrap_err(), "the number `5`, expected a list"),
            (with(r#", "bars": [{"label": "a", "good": -1}]"#).unwrap_err(), "whole number that is not below 0"),
            (with(r#", "bars": [{"label": "a", "good": 1.5}]"#).unwrap_err(), "whole number that is not below 0"),
            (with(r#", "bars": [5]"#).unwrap_err(), "expected an object"),
            (many("numbers", 5), "it has 5 `numbers`; at most 4 fit"),
            (Form::read(&[0xff, 0xfe], NOW).unwrap_err(), "no text in UTF-8"),
            (Form::read(&vec![b' '; MAX_BYTES + 1], NOW).unwrap_err(), "more than 32 KB"),
        ] {
            assert!(found.contains(says), "{found}\nshould say: {says}");
        }
        let bars: Vec<String> = (0..13).map(|i| format!(r#"{{"label": "{i}"}}"#)).collect();
        assert!(with(&format!(r#", "bars": [{}]"#, bars.join(","))).unwrap_err().contains("at most 12 fit"));
        let long = format!(r#"{{"version": 1, "title": "{}", "measured": "2026-12-26", "bars": []}}"#, "x".repeat(81));
        assert!(read(&long).unwrap_err().contains("`title` has 81 characters"));
        let field = with(&format!(r#", "{}": 1"#, "<img src=x onerror=alert(1)>".repeat(40))).unwrap_err();
        assert!(field.chars().count() < 300, "a reason stays short: {field}");
    }

    fn landed(n: i64, text: Option<&str>) -> (Changed, Option<Vec<u8>>) {
        let change = Changed {
            commit: format!("{n:040}"),
            subject: format!("Merge task/T-{n:03}: Count again"),
            at: n * 1000,
            id: text.map(|_| "a".repeat(40)),
        };
        (change, text.map(|t| t.as_bytes().to_vec()))
    }

    fn counted(n: u32) -> String {
        format!(
            r#"{{"version": 1, "title": "Cases", "measured": "2026-12-26", "numbers": [{{"label": "Ready", "value": {n}}}]}}"#
        )
    }

    #[test]
    fn a_file_that_cannot_be_read_does_not_take_the_last_good_one_away() {
        let (one, two) = (counted(1), counted(2));
        let mut all = vec![landed(1, Some(&one)), landed(2, Some(&two)), landed(3, Some("{")), landed(4, Some("[]"))];
        let of = |all: &[(Changed, Option<Vec<u8>>)]| {
            let newest_first: Vec<_> = all.iter().rev().cloned().collect();
            Progress::of("docs/progress.json", &newest_first, NOW)
        };
        let p = of(&all);
        let present = p.present.unwrap();
        assert_eq!((present.form.numbers[0].value, present.landing.task.as_deref()), (2.0, Some("T-002")));
        assert_eq!(
            p.history.iter().map(|h| (h.at, h.values[0])).collect::<Vec<_>>(),
            [(1000, Some(1.0)), (2000, Some(2.0))]
        );
        let unread = p.unread.unwrap();
        assert_eq!((unread.since.task.as_deref(), unread.since.at), (Some("T-003"), 3000), "since the first of them");
        assert!(unread.why.contains("wrong type"), "why the newest cannot be read: {}", unread.why);

        all.push(landed(5, Some(&counted(3))));
        let p = of(&all);
        assert_eq!((p.present.unwrap().form.numbers[0].value, p.unread, p.history.len()), (3.0, None, 3));

        let p = of(&[landed(1, Some("{"))]);
        assert!(p.present.is_none() && p.history.is_empty() && p.unread.is_some(), "never a good one");
        let mut long = landed(6, Some(&one));
        long.1 = None;
        assert!(of(&[long]).unread.unwrap().why.contains("32 KB"));
        let p = of(&[landed(1, Some("{")), landed(2, None), landed(3, Some(&one))]);
        assert_eq!((p.unread, p.history.len()), (None, 1), "it was away in between");
    }

    #[test]
    fn a_number_that_came_later_has_no_value_before() {
        let both = r#"{"version": 1, "title": "t", "measured": "2026-12-26",
                       "numbers": [{"label": "Right", "value": 90}, {"label": "Ready", "value": 7}]}"#;
        let p = Progress::of("f", &[landed(2, Some(both)), landed(1, Some(&counted(5)))], NOW);
        assert_eq!(p.history[0].values, [None, Some(5.0)], "in the order of the present ones");
        let mut late = landed(NOW / 1000 + 900, Some(both));
        late.0.subject = "Bring what was counted by hand".into();
        let present = Progress::of("f", &[late], NOW).present.unwrap();
        assert_eq!((present.landing.at, present.landing.task), (NOW, None), "a clock that is ahead, and no task");
    }
}
