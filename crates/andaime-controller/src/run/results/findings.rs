//! `docs/findings/*.jsonl`: what a project found, and what of it was confirmed and how. One finding
//! a line, in as many files as the project likes, so that many agents can add to it at once.

use super::form::{line, lines, object, reason, some, told, when};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use url::Url;

/// The lines that are read of all files together.
const LINES: usize = 20_000;
/// The faults that are told one by one; the rest is only counted.
const TOLD: usize = 20;
/// The groups and results that are offered to choose from.
const CHOICES: usize = 100;
const ID_CHARS: usize = 200;
const TITLE_CHARS: usize = 200;
const GROUP_CHARS: usize = 60;
const RESULT_CHARS: usize = 40;
const HOWS: usize = 8;
const HOW_CHARS: usize = 300;
const PROOF_CHARS: usize = 2_000;
const LINKS: usize = 5;
const LINK_CHARS: usize = 500;
const QUERY_CHARS: usize = 500;
const WORD_CHARS: usize = 30;
/// The largest count: up to here every whole number is exact in the panel.
const MOST: u64 = 9_000_000_000_000_000;

/// How sure the project is of a finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// One witness says so.
    Found,
    /// It was looked at again, in a way the line names.
    Confirmed,
    /// Two who looked do not agree.
    Disputed,
    /// It turned out to be wrong.
    Withdrawn,
}

/// A line as its project writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    id: String,
    title: String,
    #[serde(default)]
    group: String,
    #[serde(default)]
    result: String,
    state: State,
    #[serde(default)]
    how: Vec<String>,
    #[serde(default)]
    proof: String,
    #[serde(default)]
    links: Vec<String>,
    at: String,
    #[serde(default)]
    seen: Option<Seen>,
}

/// How far a finding reaches: how many of its kind a public question counted. It says how many there
/// are to see, never how many of them have the fault.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seen {
    pub count: u64,
    /// What was counted: all of this `version`, `model`, `maker`, or another word of the project.
    pub of: String,
    /// What they are called: `devices`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub noun: String,
    /// The question that was asked, as it was asked.
    pub query: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// A finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub result: String,
    pub state: State,
    /// It was written as confirmed, without a word on how: it counts as found.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub claimed: bool,
    pub how: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub proof: String,
    pub links: Vec<String>,
    /// The day or the moment, as it was written.
    pub at: String,
    #[serde(skip)]
    ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seen: Option<Seen>,
    pub file: String,
    pub line: usize,
}

/// What of the files could not be read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Fault {
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub why: String,
    /// The file that has the same id already, where that is the fault.
    #[serde(skip)]
    pub(super) first: Option<String>,
}

/// All findings of a project, the newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Findings {
    pub all: Vec<Finding>,
    pub faults: Vec<Fault>,
}

fn link(what: &str, text: &str) -> Result<String, String> {
    let text = some(what, line(what, text, LINK_CHARS)?)?;
    let url = Url::parse(&text).ok().filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host());
    let url = url.ok_or_else(|| format!("a link in `{what}` is no http or https address"))?;
    // `https://known.example@other.example` looks like another place than it is.
    let plain = url.username().is_empty() && url.password().is_none();
    if plain { Ok(url.into()) } else { Err(format!("a link in `{what}` holds a user name")) }
}

fn most<T>(what: &str, all: &[T], max: usize) -> Result<(), String> {
    if all.len() > max { Err(format!("`{what}` has {} entries; at most {max} fit", all.len())) } else { Ok(()) }
}

impl Seen {
    fn checked(self, now: i64) -> Result<Self, String> {
        if self.count > MOST {
            return Err("`seen.count` is too large".into());
        }
        let at = self.at.trim().to_owned();
        when("seen.at", &at, now)?;
        let noun = line("seen.noun", &self.noun, WORD_CHARS)?;
        let judged = noun.to_lowercase();
        if ["affected", "vulnerable", "exploitable", "infected"].iter().any(|word| judged.contains(word)) {
            return Err(format!(
                "`seen.noun` is \"{noun}\": the count says how many can be seen, not how many have the fault"
            ));
        }
        Ok(Self {
            count: self.count,
            of: some("seen.of", line("seen.of", &self.of, WORD_CHARS)?)?,
            noun,
            query: some("seen.query", line("seen.query", &self.query, QUERY_CHARS)?)?,
            at,
            link: self.link.map(|l| link("seen.link", &l)).transpose()?,
        })
    }
}

impl Finding {
    fn read(text: &str, (file, no): (&str, usize), now: i64) -> Result<Self, String> {
        let w: Written = serde_json::from_str(object(text)?).map_err(|e| reason(&e))?;
        most("how", &w.how, HOWS)?;
        most("links", &w.links, LINKS)?;
        let how = w.how.iter().map(|how| some("how", line("how", how, HOW_CHARS)?)).collect::<Result<Vec<_>, _>>()?;
        // Nothing is called confirmed without saying how.
        let claimed = w.state == State::Confirmed && how.is_empty();
        let at = w.at.trim().to_owned();
        Ok(Self {
            id: some("id", line("id", &w.id, ID_CHARS)?)?,
            title: some("title", line("title", &w.title, TITLE_CHARS)?)?,
            group: line("group", &w.group, GROUP_CHARS)?,
            result: line("result", &w.result, RESULT_CHARS)?,
            state: if claimed { State::Found } else { w.state },
            claimed,
            how,
            proof: lines("proof", &w.proof, PROOF_CHARS)?,
            links: w.links.iter().map(|l| link("links", l)).collect::<Result<_, _>>()?,
            ms: when("at", &at, now)?,
            at,
            seen: w.seen.map(|seen| seen.checked(now)).transpose()?,
            file: file.to_owned(),
            line: no,
        })
    }

    /// Whether `words`, all in small letters, are all somewhere in it.
    fn holds(&self, words: &[String]) -> bool {
        let query = self.seen.as_ref().map_or("", |seen| &seen.query);
        let texts = [&self.id, &self.title, &self.group, &self.result, &self.proof, query];
        let low: Vec<String> =
            texts.into_iter().chain(self.how.iter().map(String::as_str)).map(str::to_lowercase).collect();
        words.iter().all(|word| low.iter().any(|text| text.contains(word)))
    }

    fn asked(&self) -> Option<&str> {
        self.seen.as_ref().map(|seen| seen.query.as_str())
    }
}

/// A file of findings, in the order of the names: what it holds, or why it was not read.
pub(super) type File = (String, Result<Vec<u8>, String>);

impl Findings {
    /// Reads the files. What cannot be read is left out and named; the rest is there.
    pub(super) fn read(files: &[File], now: i64) -> Self {
        let mut found = Self::default();
        let mut places: HashMap<String, (usize, usize)> = HashMap::new();
        let mut left = LINES;
        for (nth, (file, held)) in files.iter().enumerate() {
            let fault =
                |line: Option<usize>, why: &str| Fault { file: file.clone(), line, why: told(why), first: None };
            let bytes = match held {
                Ok(bytes) => bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(bytes),
                Err(why) => {
                    found.faults.push(fault(None, why));
                    continue;
                }
            };
            for (i, bytes) in bytes.split(|b| *b == b'\n').enumerate() {
                let no = i + 1;
                if bytes.trim_ascii().is_empty() {
                    continue;
                }
                if left == 0 {
                    let why = format!("from line {no} on it is left out: at most {LINES} lines are read in all");
                    found.faults.push(fault(None, &why));
                    break;
                }
                left -= 1;
                let read = std::str::from_utf8(bytes)
                    .map_err(|_| "it is no text in UTF-8".to_owned())
                    .and_then(|text| Finding::read(text, (file, no), now));
                let one = match read {
                    Ok(one) => one,
                    Err(why) => {
                        found.faults.push(fault(Some(no), &why));
                        continue;
                    }
                };
                if let Some((first, at)) = places.get(&one.id) {
                    let first = files.get(*first).map_or("", |(name, _)| name);
                    let why = format!("the id \"{}\" is in {first}, line {at}, already: that one is shown", one.id);
                    found.faults.push(Fault { first: Some(first.to_owned()), ..fault(Some(no), &why) });
                    continue;
                }
                places.insert(one.id.clone(), (nth, no));
                found.all.push(one);
            }
        }
        // Of one day, those further down were written later.
        found.all.sort_by(|a, b| (b.ms, &a.file, b.line).cmp(&(a.ms, &b.file, a.line)));
        found
    }

    pub(super) fn states(&self) -> HashMap<&str, State> {
        self.all.iter().map(|f| (f.id.as_str(), f.state)).collect()
    }
}

/// Which of the findings are asked for.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    #[serde(default)]
    pub state: Option<State>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub result: Option<String>,
    /// Words that are all in it.
    #[serde(default)]
    pub q: Option<String>,
    /// Only those whose number came from this question.
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub sort: Sort,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub limit: Option<usize>,
    /// The commit whose findings are known already: the others are marked.
    #[serde(default)]
    pub since: Option<String>,
    /// The sample's, for the panel's demo.
    #[serde(default)]
    pub demo: Option<String>,
    /// Which project it is about: who may read it is decided with this before a question gets here.
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    #[default]
    Newest,
    /// Those that reach furthest first.
    Seen,
}

/// The most of a page, and what it has when nothing is said.
const PAGE: (usize, usize) = (200, 50);

/// How many there are of each state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct States {
    pub found: usize,
    pub confirmed: usize,
    pub disputed: usize,
    pub withdrawn: usize,
}

/// A group or a result, and how many findings have it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Choice {
    pub name: String,
    pub count: usize,
}

/// What is new about a finding since it was last looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum News {
    New,
    /// It was there, in another state.
    Changed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Row {
    #[serde(flatten)]
    pub finding: Finding,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub news: Option<News>,
    /// The findings whose number came from the same question, itself among them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked: Option<usize>,
}

/// A page of the findings, and what is said about all of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Page {
    /// Main as it was read.
    pub commit: String,
    pub total: usize,
    pub states: States,
    pub groups: Vec<Choice>,
    pub results: Vec<Choice>,
    /// The new and the changed ones, when it was said since when.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub news: Option<usize>,
    /// Those that were asked for, on all pages.
    pub matching: usize,
    pub offset: usize,
    pub list: Vec<Row>,
    pub faults: usize,
    /// The first of the faults.
    pub told: Vec<Fault>,
}

impl Page {
    /// What was asked for of `findings`, compared with the states of those `known` already.
    pub(super) fn of(commit: &str, findings: &Findings, known: Option<&Findings>, ask: &Ask) -> Self {
        let mut states = States::default();
        let (mut groups, mut results, mut asked) = (BTreeMap::new(), BTreeMap::new(), HashMap::new());
        for f in &findings.all {
            *match f.state {
                State::Found => &mut states.found,
                State::Confirmed => &mut states.confirmed,
                State::Disputed => &mut states.disputed,
                State::Withdrawn => &mut states.withdrawn,
            } += 1;
            *groups.entry(f.group.as_str()).or_insert(0) += 1;
            *results.entry(f.result.as_str()).or_insert(0) += 1;
            if let Some(query) = f.asked() {
                *asked.entry(query).or_insert(0) += 1;
            }
        }
        let known = known.map(Findings::states);
        let news = |f: &Finding| match known.as_ref()?.get(f.id.as_str()) {
            None => Some(News::New),
            Some(state) => (*state != f.state).then_some(News::Changed),
        };
        let words: Vec<String> = ask.q.iter().flat_map(|q| q.split_whitespace()).map(str::to_lowercase).collect();
        let is = |want: &Option<String>, has: &str| want.as_deref().is_none_or(|want| want == has);
        let mut matching: Vec<&Finding> = findings
            .all
            .iter()
            .filter(|f| ask.state.is_none_or(|state| state == f.state))
            .filter(|f| is(&ask.group, &f.group) && is(&ask.result, &f.result))
            .filter(|f| is(&ask.question, f.asked().unwrap_or_default()))
            .filter(|f| words.is_empty() || f.holds(&words))
            .collect();
        if ask.sort == Sort::Seen {
            // The sort keeps the order of those that are equal.
            matching.sort_by_key(|f| Reverse(f.seen.as_ref().map(|seen| seen.count)));
        }
        let row = |f: &&Finding| Row {
            finding: (*f).clone(),
            news: news(f),
            asked: f.asked().and_then(|query| asked.get(query).copied()),
        };
        let limit = ask.limit.map_or(PAGE.1, |limit| limit.clamp(1, PAGE.0));
        Self {
            commit: commit.to_owned(),
            total: findings.all.len(),
            states,
            groups: choices(&groups),
            results: choices(&results),
            news: known.is_some().then(|| findings.all.iter().filter(|f| news(f).is_some()).count()),
            matching: matching.len(),
            offset: ask.offset,
            list: matching.iter().skip(ask.offset).take(limit).map(row).collect(),
            faults: findings.faults.len(),
            told: findings.faults.iter().take(TOLD).cloned().collect(),
        }
    }
}

/// Those with a name, the most frequent first.
fn choices(all: &BTreeMap<&str, usize>) -> Vec<Choice> {
    let mut all: Vec<Choice> = all
        .iter()
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, count)| Choice { name: (*name).to_owned(), count: *count })
        .collect();
    all.sort_by_key(|c| Reverse(c.count));
    all.truncate(CHOICES);
    all
}

/// A fault in one line: `docs/findings/a.jsonl, line 3: …`.
impl Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.file)?;
        if let Some(line) = self.line {
            write!(f, ", line {line}")?;
        }
        write!(f, ": {}", self.why)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const NOW: i64 = 1_798_300_000_000;

    fn full() -> Value {
        json!({
            "id": "router-1.4/LEAK-7", "title": "LEAK-7 in Router 1.4", "group": "Routers", "result": "present",
            "state": "confirmed", "how": ["two judges agreed without seeing each other", "the mended code is missing"],
            "proof": "resolver 2.80\nThe mend came with 2.83.", "links": ["https://example.org/LEAK-7"], "at": "2026-12-26",
            "seen": {"count": 12300, "of": "model", "noun": "devices", "query": "title:\"Router 1.4\" -tags:trap",
                     "at": "2026-12-26", "link": "https://search.example.org/?q=1"},
        })
    }

    /// The full line with these fields put in, or taken out where they are null.
    fn line_with(more: &Value) -> String {
        let mut line = full();
        for (key, value) in more.as_object().unwrap() {
            if value.is_null() {
                line.as_object_mut().unwrap().remove(key);
            } else {
                line[key] = value.clone();
            }
        }
        line.to_string()
    }

    fn files(all: &[(&str, &str)]) -> Findings {
        let files: Vec<File> = all.iter().map(|(n, t)| ((*n).to_owned(), Ok(t.as_bytes().to_vec()))).collect();
        Findings::read(&files, NOW)
    }

    fn why(more: &Value) -> String {
        let read = files(&[("a.jsonl", &line_with(more))]);
        assert!(read.all.is_empty(), "{more} was read");
        read.faults[0].to_string()
    }

    #[test]
    fn a_whole_line_and_the_least_of_one_are_read() {
        let least = json!({"id": "b", "title": "B", "state": "found", "at": "2026-12-25T10:00Z"}).to_string();
        let read = files(&[("a.jsonl", &format!("\u{feff}{}\r\n\r\n{least}\n", full()))]);
        assert_eq!(read.faults, []);
        let [one, two] = &read.all[..] else { panic!("{read:?}") };
        assert_eq!((one.line, two.line, one.claimed), (1, 3, false));
        assert_eq!(one.seen.as_ref().unwrap().query, "title:\"Router 1.4\" -tags:trap");
        let shown = serde_json::to_value(two).unwrap();
        assert_eq!(
            shown,
            json!({"id": "b", "title": "B", "state": "found", "how": [], "links": [], "at": "2026-12-25T10:00Z",
                   "file": "a.jsonl", "line": 3})
        );
    }

    #[test]
    fn nothing_is_confirmed_without_saying_how() {
        let read = files(&[("a.jsonl", &line_with(&json!({"how": []})))]);
        assert_eq!((read.all[0].state, read.all[0].claimed), (State::Found, true));
        assert!(why(&json!({"how": [" "]})).contains("`how` is empty"), "nor with an empty word");
        let read = files(&[("a.jsonl", &line_with(&json!({"how": [], "state": "disputed"})))]);
        assert_eq!((read.all[0].state, read.all[0].claimed), (State::Disputed, false));
    }

    #[test]
    fn a_line_that_cannot_be_read_is_left_out_and_named() {
        for (more, says) in [
            (json!({"severity": "high"}), "a.jsonl, line 1: unknown field `severity`"),
            (json!({"id": null}), "missing field `id`"),
            (json!({"at": null}), "missing field `at`"),
            (json!({"at": "yesterday"}), "`at` is no day"),
            (json!({"at": "2030-01-01"}), "`at` is still to come"),
            (json!({"state": "sure"}), "unknown variant `sure`, expected one of `found`, `confirmed`"),
            (json!({"title": "x".repeat(201)}), "`title` has 201 characters"),
            (json!({"title": "a\u{202e}b"}), "cannot be seen"),
            (json!({"how": vec!["a"; 9]}), "`how` has 9 entries; at most 8 fit"),
            (json!({"proof": "x".repeat(2001)}), "`proof` has 2001"),
            (json!({"links": vec!["https://a.example"; 6]}), "`links` has 6 entries"),
            (json!({"links": ["javascript:alert(1)"]}), "no http or https address"),
            (json!({"links": ["data:text/html,<script>"]}), "no http or https address"),
            (json!({"links": ["/relative"]}), "no http or https address"),
            (json!({"links": ["https://known.example@other.example/"]}), "holds a user name"),
            (json!({"seen": {"count": -1, "of": "model", "query": "q", "at": "2026-12-26"}}), "not below 0"),
            (json!({"seen": {"count": 1, "of": "model", "query": " ", "at": "2026-12-26"}}), "`seen.query` is empty"),
            (json!({"seen": {"count": 1, "of": "model", "query": "q"}}), "missing field `at`"),
            (
                json!({"seen": {"count": 1, "of": "model", "query": "q", "at": "2026-12-26", "link": "ftp://a.example"}}),
                "`seen.link` is no http",
            ),
            (
                json!({"seen": {"count": 1, "of": "model", "noun": "Vulnerable devices", "query": "q", "at": "2026-12-26"}}),
                "not how many have the fault",
            ),
        ] {
            let found = why(&more);
            assert!(found.contains(says), "{found}\nshould say: {says}");
        }
        let good = full().to_string();
        let read = files(&[("a.jsonl", &format!("{{\n{good}\nnot json")), ("b.jsonl", "[]")]);
        assert_eq!(read.all.len(), 1, "the rest still shows");
        let at: Vec<_> = read.faults.iter().map(|f| (f.file.as_str(), f.line)).collect();
        assert_eq!(at, [("a.jsonl", Some(1)), ("a.jsonl", Some(3)), ("b.jsonl", Some(1))]);
        let hostile = why(&json!({"<img src=x onerror=alert(1)>": 1}));
        assert!(hostile.contains("<img src=x onerror=alert(1)>"), "said as it is; the panel shows text: {hostile}");
        let read = Findings::read(
            &[("a.jsonl".into(), Err("it is too long".into())), ("b.jsonl".into(), Ok(vec![0xff]))],
            NOW,
        );
        assert_eq!(read.faults[0].to_string(), "a.jsonl: it is too long");
        assert!(read.faults[1].why.contains("UTF-8"));
    }

    #[test]
    fn the_first_of_two_with_one_id_is_shown_and_the_other_named() {
        let other = line_with(&json!({"title": "Another", "at": "2026-12-26T12:00Z"}));
        let read = files(&[("a.jsonl", &format!("\n{}", full())), ("b.jsonl", &other)]);
        assert_eq!((read.all.len(), read.all[0].title.as_str()), (1, "LEAK-7 in Router 1.4"));
        assert_eq!(
            read.faults[0].to_string(),
            "b.jsonl, line 1: the id \"router-1.4/LEAK-7\" is in a.jsonl, line 2, already: that one is shown"
        );
    }

    #[test]
    fn only_so_many_lines_are_read_in_all() {
        let many: String = (0..LINES - 1)
            .map(|i| format!("{{\"id\":\"{i}\",\"title\":\"t\",\"state\":\"found\",\"at\":\"2026-12-26\"}}\n"))
            .collect();
        let read = files(&[("a.jsonl", &many), ("b.jsonl", &format!("{}\n\n{{}}\n{{}}", full())), ("c.jsonl", "{}")]);
        assert_eq!(read.all.len(), LINES);
        let said: Vec<String> = read.faults.iter().map(Fault::to_string).collect();
        assert_eq!(said.len(), 2, "each file once: {said:?}");
        assert!(said[0].starts_with("b.jsonl: from line 3 on it is left out") && said[1].starts_with("c.jsonl"));
    }

    fn some_of_each() -> Findings {
        let line = |id: &str, more: &Value| {
            let mut more = more.clone();
            more["id"] = json!(id);
            more["title"] = json!(format!("Finding {id}"));
            line_with(&more)
        };
        let seen = |count: u32, query: &str| json!({"count": count, "of": "model", "query": query, "at": "2026-12-26"});
        files(&[
            (
                "a.jsonl",
                &[
                    line("one", &json!({"at": "2026-12-20", "seen": seen(5, "ask b")})),
                    line("two", &json!({"at": "2026-12-20", "state": "found", "seen": null, "group": "Cameras"})),
                    line("three", &json!({"at": "2026-12-26", "result": "gone", "seen": seen(90, "ask a")})),
                ]
                .join("\n"),
            ),
            ("b.jsonl", &line("four", &json!({"at": "2026-12-24", "state": "withdrawn", "seen": seen(90, "ask a")}))),
        ])
    }

    fn ids(page: &Page) -> Vec<&str> {
        page.list.iter().map(|row| row.finding.id.as_str()).collect()
    }

    #[test]
    fn a_page_is_what_was_asked_for() {
        let all = some_of_each();
        let page = |ask: Ask| Page::of("c", &all, None, &ask);
        let some = |t: &str| Some(t.to_owned());
        let p = page(Ask::default());
        assert_eq!(ids(&p), ["three", "four", "two", "one"], "the newest first, of one day the later line");
        assert_eq!((p.total, p.matching, p.news), (4, 4, None));
        assert_eq!(p.states, States { found: 1, confirmed: 2, disputed: 0, withdrawn: 1 });
        assert_eq!(
            p.groups,
            [Choice { name: "Routers".into(), count: 3 }, Choice { name: "Cameras".into(), count: 1 }]
        );
        assert_eq!(p.list.iter().map(|r| r.asked).collect::<Vec<_>>(), [Some(2), Some(2), None, Some(1)]);

        let p = page(Ask { state: Some(State::Confirmed), ..Ask::default() });
        assert_eq!((ids(&p), p.total, p.states.found), (vec!["three", "one"], 4, 1), "the counts are of all");
        assert_eq!(ids(&page(Ask { group: some("Cameras"), ..Ask::default() })), ["two"]);
        assert_eq!(ids(&page(Ask { result: some("gone"), ..Ask::default() })), ["three"]);
        assert_eq!(ids(&page(Ask { question: some("ask a"), ..Ask::default() })), ["three", "four"]);
        let words = page(Ask { q: some("JUDGES  leak-7 three"), ..Ask::default() });
        assert_eq!(ids(&words), Vec::<&str>::new(), "each word has to be somewhere");
        assert_eq!(ids(&page(Ask { q: some("JUDGES  three"), ..Ask::default() })), ["three"]);
        assert_eq!(ids(&page(Ask { q: some("ask b"), ..Ask::default() })), ["one"]);
        assert_eq!(ids(&page(Ask { q: some("nowhere"), ..Ask::default() })), Vec::<&str>::new());
        assert_eq!(ids(&page(Ask { sort: Sort::Seen, ..Ask::default() })), ["three", "four", "one", "two"]);
        let p = page(Ask { offset: 1, limit: Some(2), ..Ask::default() });
        assert_eq!((ids(&p), p.matching, p.offset), (vec!["four", "two"], 4, 1));
        assert_eq!(page(Ask { offset: 99, limit: Some(0), ..Ask::default() }).list, []);
    }

    #[test]
    fn what_is_new_since_a_commit_is_marked() {
        let all = some_of_each();
        let mut before = all.clone();
        before.all.retain(|f| f.id != "four");
        before.all.iter_mut().filter(|f| f.id == "one").for_each(|f| f.state = State::Found);
        let page = Page::of("c", &all, Some(&before), &Ask::default());
        let news: Vec<_> = page.list.iter().map(|row| row.news).collect();
        assert_eq!((news, page.news), (vec![None, Some(News::New), None, Some(News::Changed)], Some(2)));
    }
}
