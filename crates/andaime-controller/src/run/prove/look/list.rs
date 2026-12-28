//! The list of outcomes while it is written: files in a folder of its writer's checkout, and what
//! code can say about them. Everything that is wrong is said at once.

use super::passages::{Passages, plain, spans};
use crate::run::prove::{MAX_OUTCOMES, needed, unfit};
use andaime_store::{OutcomeData, OutcomeStep};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The folder the list is in. It never gets to main.
pub(super) const FOLDER: &str = "outcome-list";
/// The most the folder may hold, in bytes.
pub(super) const MAX_BYTES: usize = 2 * 1024 * 1024;
/// The files of the outcomes, one for each, and the one with everything else.
const OUTCOMES: &str = "outcomes/";
const REST: &str = "rest.json";
/// The steps of an outcome that is made from a brief.
pub(super) const FEWEST_STEPS: usize = 2;
pub(super) const MOST_STEPS: usize = 10;
/// The first outcome is built before anything else can begin: it has no more steps than this.
pub(super) const FIRST_STEPS: usize = 5;
/// The most questions for the owner. What matters less is decided, and shows in the steps.
pub(super) const MAX_QUESTIONS: usize = 6;
/// The most outcomes that are asked back at once, each with its file.
const TOLD: usize = 6;
/// A quotation shorter than this must be a whole passage.
const QUOTE_CHARS: usize = 8;
/// Between two quotations of one outcome.
const BETWEEN: &str = " \u{2026} ";
/// What nobody who uses the product can see.
const INSIDE: [&str; 21] = [
    "best practice",
    "best practices",
    "clean code",
    "code coverage",
    "code is clean",
    "code is documented",
    "code is readable",
    "code is tested",
    "code quality",
    "code review",
    "design pattern",
    "design patterns",
    "integration tests",
    "maintainable",
    "readable code",
    "refactored",
    "technical debt",
    "test coverage",
    "unit test",
    "unit tests",
    "well-structured code",
];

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

/// One answer to a question.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Choice {
    pub label: String,
    pub means: String,
}

/// An outcome and the passages it comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Item {
    pub id: String,
    pub rank: i64,
    pub data: OutcomeData,
    pub from: BTreeSet<usize>,
}

/// Passages that lead to no outcome, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Aside {
    pub lines: BTreeSet<usize>,
    pub why: String,
}

/// An outcome that is on the list no more although its words still stand in the brief, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Gone {
    pub id: String,
    pub why: String,
}

/// What the brief leaves open. The first of its options holds until the owner answers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Question {
    pub asks: String,
    pub lines: BTreeSet<usize>,
    pub outcomes: Vec<String>,
    pub options: Vec<Choice>,
}

impl Question {
    /// The question with an answer, as whoever builds reads it.
    pub(super) fn with(&self, answer: &str, owner: bool) -> String {
        let who = if owner { "The owner says" } else { "Until the owner says otherwise" };
        format!("{} {who}: {answer}", self.asks)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct List {
    /// By their rank.
    pub items: Vec<Item>,
    pub aside: Vec<Aside>,
    pub questions: Vec<Question>,
    pub gone: Vec<Gone>,
}

/// The list that holds, when it is looked at again because the owner said something new.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Now {
    pub outcomes: BTreeMap<String, OutcomeData>,
    /// The files of that list, by their names.
    pub files: BTreeMap<String, String>,
    /// The outcomes that rest on what changed. The others stay as they are.
    pub touched: BTreeSet<String>,
    /// The passages that are new.
    pub fresh: BTreeSet<usize>,
    /// The passages that need nothing more: the owner made the list they belong to, or decided.
    pub settled: BTreeSet<usize>,
    /// The questions the owner has answered.
    pub decided: Vec<String>,
}

/// What the owner's words of an outcome are, without what the machine added.
pub(super) fn words(data: &OutcomeData) -> (&str, &str, Vec<(&str, bool)>) {
    (&data.says, &data.kind, data.steps.iter().map(|s| (s.says.as_str(), s.after_restart)).collect())
}

/// The words of the brief that `data` comes from.
fn quotes(data: &OutcomeData) -> impl Iterator<Item = &str> {
    data.source.split(BETWEEN).filter(|q| !q.is_empty())
}

/// Whether `why` says something, in a sentence or two.
fn is_reason(why: &str) -> bool {
    why.split_whitespace().count() >= 2 && why.chars().count() <= 300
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

/// The phrase in `text` about what only an insider sees.
fn inside(text: &str) -> Option<&'static str> {
    let text = text.to_lowercase();
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
    INSIDE.into_iter().find(|phrase| {
        text.match_indices(phrase).any(|(at, _)| {
            let (before, after) =
                (text.get(..at).unwrap_or_default(), text.get(at + phrase.len()..).unwrap_or_default());
            edge(before.chars().next_back()) && edge(after.chars().next())
        })
    })
}

impl List {
    /// The list in `files`, by their path below its folder.
    ///
    /// # Errors
    /// Everything that keeps it from being read.
    pub(super) fn read(files: &BTreeMap<String, Vec<u8>>) -> Result<Self, Vec<String>> {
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
    pub(super) fn files(&self) -> BTreeMap<String, String> {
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

    /// Everything that is wrong with the list for a brief with `passages`. `now`: the list that
    /// holds, where there is one.
    pub(super) fn faults(&self, passages: &Passages, now: Option<&Now>) -> Vec<String> {
        let mut wrong = Vec::new();
        if self.items.len() > MAX_OUTCOMES {
            wrong.push(format!(
                "{} outcomes; at most {MAX_OUTCOMES}: put together what one person does in one go",
                self.items.len()
            ));
        }
        let all: BTreeMap<&str, &OutcomeData> = self.items.iter().map(|i| (i.id.as_str(), &i.data)).collect();
        let by_id: HashMap<&str, &Item> = self.items.iter().map(|i| (i.id.as_str(), i)).collect();
        for (n, item) in self.items.iter().enumerate() {
            let earlier = self.items.get(..n).unwrap_or_default();
            let say = |why: String| format!("`{}`: {why}", item.id);
            let held = now.and_then(|now| now.outcomes.get(&item.id));
            let same = held.is_some_and(|held| words(held) == words(&item.data));
            wrong.extend(unfit(&item.id, &item.data, &all).into_iter().map(say));
            wrong.extend(item.beside(earlier, &by_id).into_iter().map(say));
            if !same {
                wrong.extend(item.alone(passages).into_iter().map(say));
            }
            if let (Some(now), false) = (now, same)
                && held.is_some()
                && !now.touched.contains(&item.id)
                && item.from.is_disjoint(&now.fresh)
            {
                wrong.push(say(
                    "nothing it rests on has changed, so its words stay as they are. If a new line changes it, name that \
                     line in `from`"
                        .into(),
                ));
            }
        }
        // One that is on the list already was begun as it is: to make it thinner now would only undo it.
        let begun = |item: &Item| now.is_some_and(|now| now.outcomes.contains_key(&item.id));
        if let Some(first) = self.items.first().filter(|first| !begun(first)) {
            wrong.extend(first.first().into_iter().map(|why| format!("`{}` comes first: {why}", first.id)));
        }
        wrong.extend(self.uncovered(passages, now));
        wrong.extend(self.unasked(&by_id, now));
        wrong.extend(self.dropped(passages, now));
        wrong
    }

    /// Why the outcome `id`, which was on the list before, is on it no more. `None`: nobody says so.
    pub(super) fn why_gone(&self, id: &str) -> Option<&str> {
        self.gone.iter().find(|gone| gone.id == id).map(|gone| gone.why.trim())
    }

    /// What is wrong with what was on the list and is no more. An outcome goes by itself only with the words it
    /// comes from: while they stand in the brief, its writer has to say why.
    fn dropped(&self, passages: &Passages, now: Option<&Now>) -> Vec<String> {
        let none = Now::default();
        let now = now.unwrap_or(&none);
        let mut wrong = Vec::new();
        let there = |id: &str| self.items.iter().any(|item| item.id == id);
        for Gone { id, why } in &self.gone {
            if there(id) {
                wrong.push(format!("`gone` names `{id}`, which is on the list"));
            } else if !now.outcomes.contains_key(id) {
                wrong.push(format!("`gone` names `{id}`, which was not on the list"));
            } else if !is_reason(why) {
                wrong.push(format!("`gone`: `{id}` needs a `why` in 2 words to 300 characters"));
            }
        }
        let brief = passages.words(&(1..=passages.list.len()).collect());
        let asked = |id: &String, data: &OutcomeData| {
            !now.touched.contains(id) || quotes(data).all(|quote| brief.contains(&plain(quote)))
        };
        let gone =
            now.outcomes.iter().filter(|(id, data)| !there(id) && self.why_gone(id).is_none() && asked(id, data));
        for (id, data) in gone.take(TOLD) {
            let name = format!("{OUTCOMES}{id}.json");
            let from = quotes(data).next().map(|q| format!(": \"{q}\"")).unwrap_or_default();
            wrong.push(format!(
                "`{id}` is gone, but the owner still asks for it{from}. Put `{FOLDER}/{name}` back. Only if they take \
                 it back elsewhere, or another outcome has all of its steps, name it in `gone` of `{REST}`: \
                 {{\"id\": \"{id}\", \"why\": \"…\"}}. The file was:\n```json\n{}\n```",
                now.files.get(&name).map_or("", |body| body.trim_end())
            ));
        }
        wrong
    }

    /// What is wrong with how the passages are accounted for.
    fn uncovered(&self, passages: &Passages, now: Option<&Now>) -> Vec<String> {
        let mut wrong = Vec::new();
        let last = passages.list.len();
        let mut named: BTreeSet<usize> = now.map(|now| now.settled.clone()).unwrap_or_default();
        named.extend(self.items.iter().flat_map(|i| &i.from));
        named.extend(self.aside.iter().flat_map(|a| &a.lines));
        named.extend(self.questions.iter().flat_map(|q| &q.lines));
        let beyond: BTreeSet<usize> = named.iter().copied().filter(|n| *n > last).collect();
        if !beyond.is_empty() {
            wrong.push(format!("the brief has the lines 1 to {last}, not {}", spans(&beyond).join(", ")));
        }
        let missing: BTreeSet<usize> = (1..=last).filter(|n| !named.contains(n)).collect();
        if let Some(first) = missing.first() {
            let words: String = passages.get(*first).unwrap_or_default().chars().take(80).collect();
            wrong.push(format!(
                "nothing comes of the lines {} of the brief (the first says \"{words}\"): name each in `from` of an \
                 outcome that covers it, or in `aside` with the reason why nothing has to be proven",
                spans(&missing).join(", ")
            ));
        }
        for aside in &self.aside {
            let at = spans(&aside.lines).join(", ");
            if aside.lines.is_empty() || !is_reason(&aside.why) {
                wrong.push(format!("`aside` {at}: it needs `lines` and `why` in 2 words to 300 characters"));
            }
        }
        wrong
    }

    /// What is wrong with the questions for the owner.
    fn unasked(&self, by_id: &HashMap<&str, &Item>, now: Option<&Now>) -> Vec<String> {
        let mut wrong = Vec::new();
        if self.questions.len() > MAX_QUESTIONS {
            wrong.push(format!(
                "{} questions; at most {MAX_QUESTIONS}: ask what would be expensive to change later, and decide the rest",
                self.questions.len()
            ));
        }
        let mut asked: BTreeSet<String> = BTreeSet::new();
        for q in &self.questions {
            let mut say = |why: &str| wrong.push(format!("the question \"{}\": {why}", q.asks));
            let chars = q.asks.chars().count();
            if !q.asks.ends_with('?') || chars > 120 || q.asks.chars().any(char::is_control) {
                say("`asks` is one line of at most 120 characters and ends with `?`");
            }
            if !asked.insert(plain(&q.asks).to_lowercase()) {
                say("it is asked twice");
            }
            if now.is_some_and(|now| now.decided.contains(&q.asks)) {
                say("the owner has answered it");
            }
            if q.lines.is_empty() {
                say("`lines` names no line of the brief that leaves it open");
            }
            if q.outcomes.is_empty() || q.outcomes.iter().any(|id| !by_id.contains_key(id.as_str())) {
                say("`outcomes` names the outcomes that change with the answer, by their ids");
            }
            let labels: BTreeSet<&str> = q.options.iter().map(|o| o.label.as_str()).collect();
            let sized = |o: &Choice| {
                (1..=32).contains(&o.label.chars().count()) && (1..=120).contains(&o.means.chars().count())
            };
            if !(2..=3).contains(&q.options.len()) || labels.len() != q.options.len() || !q.options.iter().all(sized) {
                say(
                    "`options` has 2 or 3 different answers, the one that holds until then first: `label` of at most 32 \
                     characters, and `means`, what follows from it, of at most 120",
                );
            }
        }
        wrong
    }
}

impl Item {
    /// What is wrong with it by itself.
    fn alone(&self, passages: &Passages) -> Vec<String> {
        let mut wrong = Vec::new();
        let data = &self.data;
        let steps = data.steps.len();
        if !(FEWEST_STEPS..=MOST_STEPS).contains(&steps) {
            wrong.push(format!("{steps} steps; it needs {FEWEST_STEPS} to {MOST_STEPS}"));
        }
        let mut seen = BTreeSet::new();
        if data.steps.iter().any(|s| !seen.insert(plain(&s.says).to_lowercase())) {
            wrong.push("two of its steps say the same".into());
        }
        let texts = std::iter::once(&data.says).chain(data.steps.iter().map(|s| &s.says));
        if let Some(phrase) = texts.filter_map(|t| inside(t)).next() {
            wrong.push(format!(
                "\"{phrase}\" is something only an insider could check: say what someone who uses the product sees, or \
                 set the line aside"
            ));
        }
        for (what, list, most) in [("stand_ins", &data.stand_ins, 80), ("not_here", &data.not_here, 200)] {
            if list.len() > 10 || list.iter().any(|t| t.chars().count() > most || t.chars().any(char::is_control)) {
                wrong.push(format!("`{what}`: at most 10, each one line of at most {most} characters"));
            }
        }
        if self.from.is_empty() {
            wrong.push("`from` names no line of the brief: what nobody asked for is no outcome".into());
            return wrong;
        }
        if quotes(data).next().is_none() {
            wrong.push("`quotes` is empty: copy the words of the brief it comes from".into());
        }
        let named = passages.words(&self.from);
        let single = |n: &usize| passages.get(*n).map(plain).unwrap_or_default();
        for quote in quotes(data) {
            let words = plain(quote);
            if words.chars().count() < QUOTE_CHARS && !self.from.iter().any(|n| single(n) == words) {
                wrong.push(format!("the quote \"{quote}\" is too short to say where it comes from"));
            } else if !named.contains(&words) {
                let at = (1..=passages.list.len()).find(|n| single(n).contains(&words));
                wrong.push(match at {
                    Some(at) => format!("the quote \"{quote}\" stands in line {at}, which `from` does not name"),
                    None => {
                        format!("the quote \"{quote}\" does not stand in the brief like that: copy it word for word")
                    }
                });
            }
        }
        wrong
    }

    /// What is wrong with its place among the others. `earlier`: those with a smaller rank.
    fn beside(&self, earlier: &[Self], all: &HashMap<&str, &Self>) -> Vec<String> {
        let mut wrong = Vec::new();
        if let Some(twin) = earlier.iter().find(|e| e.id.eq_ignore_ascii_case(&self.id)) {
            wrong.push(format!("`{}` has the same id but for capital letters", twin.id));
        }
        if let Some(twin) = earlier.iter().find(|e| plain(&e.data.says) == plain(&self.data.says)) {
            wrong.push(format!("`{}` says the same", twin.id));
        }
        if let Some(twin) = earlier.iter().find(|e| e.rank == self.rank) {
            wrong.push(format!("`{}` has the rank {} too", twin.id, self.rank));
        }
        for id in self.data.all_needs().map(|need| needed(need).0).filter(|id| *id != self.id) {
            let Some(other) = all.get(id) else { continue };
            if other.rank > self.rank {
                wrong.push(format!("it needs `{id}`, which has a later rank"));
            }
            if other.data.kind == "approval" {
                wrong.push(format!("it needs `{id}`, which only the owner can say yes to: nothing waits for that"));
            }
        }
        wrong
    }

    /// What keeps it from being the thinnest thing that shows that the whole product stands.
    fn first(&self) -> Vec<String> {
        let mut wrong = Vec::new();
        let data = &self.data;
        if data.all_needs().next().is_some() {
            wrong.push("it needs nothing".to_owned());
        }
        if !matches!(data.kind.as_str(), "journey" | "list") {
            wrong.push("it is a `journey`".to_owned());
        }
        if data.steps.len() > FIRST_STEPS {
            wrong.push(format!(
                "nothing else can begin before it works, so it is as thin as can be: at most {FIRST_STEPS} steps"
            ));
        }
        if !data.stand_ins.is_empty() {
            wrong.push("it uses no outside service".to_owned());
        }
        if !data.steps.iter().any(|s| s.after_restart) {
            wrong.push(
                "one step has `after_restart`: that what was done is still so, or for a command that it does the same \
                 when it is run again"
                    .to_owned(),
            );
        }
        wrong
    }
}

#[cfg(test)]
#[path = "list_tests.rs"]
pub(super) mod tests;
