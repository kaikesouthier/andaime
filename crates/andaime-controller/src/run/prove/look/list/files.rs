//! The files a list is written in: how they are read, and how a list is laid down in them again.

use super::{Aside, BETWEEN, Choice, FOLDER, Gone, Item, List, OUTCOMES, Question, REST, quotes};
use crate::run::prove::look::passages::spans;
use andaime_store::{OutcomeData, OutcomeStep};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// One passage, or several in a row: `7` or `"5-7"`.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum Span {
    One(usize),
    Text(String),
}

impl Span {
    fn numbers(&self) -> Option<std::ops::RangeInclusive<usize>> {
        let (from, to) = match self {
            Self::One(n) => (*n, *n),
            Self::Text(text) => {
                let (from, to) = text.split_once('-').unwrap_or((text, text));
                (from.trim().parse().ok()?, to.trim().parse().ok()?)
            }
        };
        (from >= 1 && from <= to && to < 1_000_000).then_some(from..=to)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OutcomeFile {
    rank: i64,
    says: String,
    kind: String,
    needs: Vec<String>,
    from: Vec<Span>,
    quotes: Vec<String>,
    steps: Vec<StepFile>,
    stand_ins: Vec<String>,
    not_here: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct StepFile {
    says: String,
    needs: Vec<String>,
    after_restart: bool,
    /// Seen behind the product's back, not by who uses it.
    behind: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RestFile {
    aside: Vec<AsideFile>,
    questions: Vec<QuestionFile>,
    gone: Vec<Gone>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AsideFile {
    lines: Vec<Span>,
    why: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct QuestionFile {
    asks: String,
    lines: Vec<Span>,
    outcomes: Vec<String>,
    options: Vec<Choice>,
}

fn read_json<T: for<'a> Deserialize<'a>>(name: &str, bytes: &[u8], wrong: &mut Vec<String>) -> Option<T> {
    serde_json::from_slice(bytes).map_err(|e| wrong.push(format!("`{name}` cannot be read: {e}"))).ok()
}

fn numbers(at: &str, given: &[Span], wrong: &mut Vec<String>) -> BTreeSet<usize> {
    let mut all = BTreeSet::new();
    for span in given {
        match span.numbers() {
            Some(numbers) => all.extend(numbers),
            None => wrong.push(format!("{at}: a line is a number like 7, several are \"5-7\"")),
        }
    }
    all
}

fn one_line(texts: Vec<String>) -> Vec<String> {
    texts.into_iter().map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect()
}

impl List {
    /// The list in `files`, by their path below its folder.
    ///
    /// # Errors
    /// Everything that keeps it from being read.
    pub(in crate::run::prove::look) fn read(files: &BTreeMap<String, Vec<u8>>) -> Result<Self, Vec<String>> {
        let mut wrong = Vec::new();
        let mut list = Self::default();
        for (path, bytes) in files {
            let Some(name) = path.strip_prefix(OUTCOMES) else { continue };
            let Some(id) = name.strip_suffix(".json") else {
                wrong.push(format!("`{path}` is no outcome: each is a file `{OUTCOMES}<id>.json`"));
                continue;
            };
            let Some(file) = read_json::<OutcomeFile>(path, bytes, &mut wrong) else { continue };
            let step = |s: StepFile| OutcomeStep {
                says: s.says.trim().to_owned(),
                door: if s.behind { "second" } else { "front" }.to_owned(),
                after_restart: s.after_restart,
                needs: one_line(s.needs),
                ..OutcomeStep::default()
            };
            list.items.push(Item {
                id: id.to_owned(),
                rank: file.rank,
                from: numbers(&format!("`{id}`"), &file.from, &mut wrong),
                data: OutcomeData {
                    says: file.says.trim().to_owned(),
                    kind: file.kind.trim().to_owned(),
                    needs: one_line(file.needs),
                    source: one_line(file.quotes).join(BETWEEN),
                    stand_ins: one_line(file.stand_ins),
                    not_here: one_line(file.not_here),
                    steps: file.steps.into_iter().map(step).collect(),
                    ..OutcomeData::default()
                },
            });
        }
        if list.items.is_empty() && wrong.is_empty() {
            wrong.push(format!("there is no outcome yet: each is a file `{FOLDER}/{OUTCOMES}<id>.json`"));
        }
        let rest = files.get(REST).and_then(|bytes| read_json::<RestFile>(REST, bytes, &mut wrong));
        let rest = rest.unwrap_or_default();
        for (n, aside) in rest.aside.into_iter().enumerate() {
            let lines = numbers(&format!("`{REST}`, `aside` {}", n + 1), &aside.lines, &mut wrong);
            list.aside.push(Aside { lines, why: aside.why.trim().to_owned() });
        }
        list.gone = rest.gone;
        for (n, q) in rest.questions.into_iter().enumerate() {
            let lines = numbers(&format!("`{REST}`, question {}", n + 1), &q.lines, &mut wrong);
            let options = q
                .options
                .into_iter()
                .map(|o| Choice { label: o.label.trim().to_owned(), means: o.means.trim().to_owned() });
            let options = options.collect();
            list.questions.push(Question {
                asks: q.asks.trim().to_owned(),
                lines,
                outcomes: one_line(q.outcomes),
                options,
            });
        }
        list.items.sort_by(|a, b| (a.rank, &a.id).cmp(&(b.rank, &b.id)));
        if wrong.is_empty() { Ok(list) } else { Err(wrong) }
    }

    /// The files a list is made of, so that another agent goes on from there.
    pub(in crate::run::prove::look) fn files(&self) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        for item in &self.items {
            let step = |s: &OutcomeStep| {
                let more = [
                    ("after_restart", s.after_restart, Value::Bool(true)),
                    ("behind", s.behind(), Value::Bool(true)),
                    ("needs", !s.needs.is_empty(), json!(s.needs)),
                ];
                let mut step = json!({"says": s.says});
                for (name, _, value) in more.into_iter().filter(|(_, on, _)| *on) {
                    if let Some(fields) = step.as_object_mut() {
                        fields.insert(name.to_owned(), value);
                    }
                }
                step
            };
            let body = json!({
                "rank": item.rank,
                "says": item.data.says,
                "kind": item.data.kind,
                "needs": item.data.needs,
                "from": spans(&item.from),
                "quotes": quotes(&item.data).collect::<Vec<_>>(),
                "steps": item.data.steps.iter().map(step).collect::<Vec<_>>(),
                "stand_ins": item.data.stand_ins,
                "not_here": item.data.not_here,
            });
            files.insert(format!("{OUTCOMES}{}.json", item.id), format!("{body:#}\n"));
        }
        let aside = |a: &Aside| json!({"lines": spans(&a.lines), "why": a.why});
        let question = |q: &Question| json!({"asks": q.asks, "lines": spans(&q.lines), "outcomes": q.outcomes, "options": q.options});
        let rest = json!({
            "aside": self.aside.iter().map(aside).collect::<Vec<_>>(),
            "questions": self.questions.iter().map(question).collect::<Vec<_>>(),
            "gone": self.gone,
        });
        files.insert(REST.to_owned(), format!("{rest:#}\n"));
        files
    }
}
