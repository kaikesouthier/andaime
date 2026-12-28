//! Tests are written at the same time, also of outcomes that need each other.
//!
//! What one takes from another ("someone is signed in") is said by the plan and by that outcome's steps, so
//! nobody waits for the other's test. Whichever is kept first counts: the machine remembers what a writer was
//! given ([`Given`]), and at the next `try_test` or `finish` it hears what is new since, by name. So the later
//! test takes the earlier one's names over instead of being begun again. The same goes for the recipe that all
//! of them add to: what two brought under one name is told to the later one, and everything else simply fits
//! together.

use super::{Proof, Recipe, needed};
use crate::run::control::quote;
use crate::run::repo;
use andaime_store::OutcomeRow;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// The most of one value of the recipe a writer is told, in characters.
const VALUE_CHARS: usize = 300;
/// The most of another outcome's names that the reader of a test is shown.
const NAMES_CHARS: usize = 1_500;
/// So many other tests, at most, does that reader compare a test with.
const COMPARED: usize = 3;

/// What the writer of a test knows of the recipe, by name with a fingerprint, and the outcomes whose tests
/// it has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Given {
    pub recipe: BTreeMap<String, String>,
    pub tests: BTreeSet<String>,
}

/// Everything `recipe` says, by what it is called.
fn items(recipe: &Recipe) -> BTreeMap<String, String> {
    let mut items = BTreeMap::new();
    if !recipe.build.trim().is_empty() {
        items.insert("the build".to_owned(), recipe.build.clone());
    }
    items.extend(recipe.env.iter().map(|(name, value)| (format!("the setting `{name}`"), value.clone())));
    for (what, services) in [("the program", &recipe.start), ("the stand-in", &recipe.stand_ins)] {
        let said = |s: &super::Service| (format!("{what} `{}`", s.name), format!("{} (ready: {})", s.start, s.ready));
        items.extend(services.iter().map(said));
    }
    items.extend(recipe.files.iter().map(|(name, text)| (format!("the file `{name}`"), text.clone())));
    items
}

/// A test with the outcome it is of.
type Test = (OutcomeRow, Proof);

/// What the test of `row` has in common with others: each outcome it needs, and its own, which others need.
fn topics(row: &OutcomeRow) -> Vec<&str> {
    row.data.all_needs().map(|need| needed(need).0).chain([row.id.as_str()]).collect()
}

/// Whether the test of `row` does what the outcome `topic` says, all of it or as far as it needs it.
fn does(row: &OutcomeRow, topic: &str) -> bool {
    row.id == topic || row.data.all_needs().any(|need| needed(need).0 == topic)
}

/// The outcomes whose tests do a part of what the test of `row` does, for each of `topics` one: that
/// outcome's own, or until it has one the first of those that need it.
fn sources(topics: &[&str], row: &OutcomeRow, others: &[Test]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for topic in topics {
        let all = others.iter().map(|(o, _)| o).filter(|o| o.id != row.id && does(o, topic));
        let first = all.min_by_key(|o| (o.id != *topic, o.rank));
        found.extend(first.filter(|o| !found.contains(&o.id)).map(|o| o.id.clone()));
    }
    found
}

/// The outcomes whose tests do a part of what the test of `row` does.
pub(super) fn kin(row: &OutcomeRow, others: &[Test]) -> Vec<String> {
    sources(&topics(row), row, others)
}

/// What is new for a writer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct News {
    /// What it is told. Empty: nothing is new.
    pub told: String,
    /// It may have to change its test for it.
    pub weighs: bool,
    /// The tests it is given now.
    pub tests: Vec<String>,
}

impl Given {
    pub(super) fn of(recipe: Option<&Recipe>, tests: &[String]) -> Self {
        let print = |(name, value): (String, String)| (name, repo::fingerprint(&value));
        Self {
            recipe: recipe.map(items).unwrap_or_default().into_iter().map(print).collect(),
            tests: tests.iter().cloned().collect(),
        }
    }

    /// What `recipe` and the tests of `others` have that the writer of the test of `row` does not know.
    /// `more`: what its own draft adds to the recipe.
    pub(super) fn news(
        &self,
        row: &OutcomeRow,
        recipe: Option<&Recipe>,
        more: Option<&Recipe>,
        others: &[Test],
    ) -> News {
        let now = recipe.map(items).unwrap_or_default();
        let new: BTreeMap<&String, &String> =
            now.iter().filter(|(name, value)| self.recipe.get(*name) != Some(&repo::fingerprint(value))).collect();
        let mine = more.map(items).unwrap_or_default();
        let twice: Vec<&str> = new
            .iter()
            .filter(|(name, value)| mine.get(**name).is_some_and(|mine| mine != **value))
            .map(|(name, _)| name.as_str())
            .collect();
        let tests = self.new_tests(row, others);
        if new.is_empty() && tests.is_empty() {
            return News::default();
        }
        let mut told = String::from(
            "### New since you began\n\nOther tests were kept meanwhile, and `given/` in your folder is as it is now.\n",
        );
        for (name, value) in &new {
            let value = match name.starts_with("the file") {
                true => "in `given/stand-ins/`".to_owned(),
                false => quote(value, VALUE_CHARS),
            };
            let _ = write!(told, "\n- The recipe has {name}: {value}");
        }
        for id in &tests {
            let _ = write!(
                told,
                "\n- `given/{id}/` is the test of {id}, which does a part of what yours does. Do that part as it does, and \
                 take over its names for pages, fields, buttons and addresses: builders can follow only one."
            );
        }
        if !twice.is_empty() {
            let _ = write!(
                told,
                "\n\nYour `recipe.json` or `stand-ins/` says something else about {}. Use what is there and take yours \
                 out. If it lacks something you need, add that so that it still does all it does now.",
                twice.join(", ")
            );
        }
        told.push('\n');
        News { told, weighs: !tests.is_empty() || !twice.is_empty(), tests }
    }

    /// The tests of the kin of `row` that its writer has not seen, where it has seen none that does the same:
    /// one is enough to agree with, for whatever was kept later agreed with that one.
    fn new_tests(&self, row: &OutcomeRow, others: &[Test]) -> Vec<String> {
        let served = |topic: &str| others.iter().any(|(o, _)| self.tests.contains(&o.id) && does(o, topic));
        let mut topics = topics(row);
        topics.retain(|topic| !served(topic));
        sources(&topics, row, others)
    }
}

/// What the writer of the test of `row` is told besides, where tests are written side by side. `fixed`: the
/// recipe is what the plan says, and nobody built it yet. `open`: the outcomes it needs that have no test.
/// `kin`: those whose tests do a part of the same.
pub(super) fn for_writer(row: &OutcomeRow, fixed: bool, open: &[&OutcomeRow], kin: &[String], plan: &str) -> String {
    let mut s = String::new();
    if fixed {
        let _ = write!(
            s,
            "\n### How the product starts is decided\n\n`given/recipe.json` is what the plan, `{plan}`, says. Nobody has \
             built it yet, and everybody goes by it: those who build and those who write the other tests at this moment. \
             So your `recipe.json` changes none of it and adds only what your test needs besides, such as a stand-in and \
             the settings that tell the product about it.\n"
        );
    }
    if open.is_empty() {
        return s;
    }
    let _ = write!(
        s,
        "\n### What it needs has no test yet\n\nThe tests of these outcomes are written at the same time as yours. Do in \
         yours what their steps say, as far as you need it, in the simplest way, and take the names of pages, fields, \
         buttons and addresses from the plan, `{plan}`, and the documents it names. Whoever writes the other test does \
         the same.\n"
    );
    for other in open {
        let _ = write!(s, "\n**{}: {}**\n\n", other.id, other.data.says.trim());
        for (n, step) in other.data.steps.iter().enumerate() {
            let _ = writeln!(s, "{}. {}", n + 1, step.says.trim());
        }
        let first = row.data.all_needs().filter_map(|need| Some(needed(need)).filter(|(id, _)| *id == other.id));
        if let Some(steps) = first.filter_map(|(_, steps)| steps).max() {
            let _ = writeln!(s, "\nYours needs the first {steps} of them.");
        }
    }
    if !kin.is_empty() {
        let list: Vec<String> = kin.iter().map(|id| format!("`given/{id}/`")).collect();
        let _ = write!(s, "\nThese tests do a part of it already: {}. Do it in the same way.\n", list.join(", "));
    }
    s.push_str("\nWhen a test that does the same is kept before yours, `try_test` or `finish` tells you: take its names over then.\n");
    s
}

/// What the reader of a test compares it with besides: the programs it adds to those the plan has, and the
/// names of the tests that do a part of the same (`kin`).
pub(super) fn for_reviewer(fixed: Option<&Recipe>, more: &Recipe, kin: &[&OutcomeRow]) -> String {
    let mut s = String::new();
    let known = |name: &str| fixed.is_some_and(|now| now.start.iter().any(|s| s.name == name));
    let added: Vec<String> = more.start.iter().filter(|s| !known(&s.name)).map(|s| format!("`{}`", s.name)).collect();
    if fixed.is_some() && !added.is_empty() {
        let _ = write!(
            s,
            "\n\n## It adds a program\n\nThe plan says which programs the product has, and nobody has built them yet. This \
             test adds {}. Send it back if one of the plan's programs can do that, or if it starts the same product \
             another time: there is one way to start it.",
            added.join(", ")
        );
    }
    let names: Vec<String> = kin
        .iter()
        .take(COMPARED)
        .map(|o| {
            let names: Vec<&str> = o.data.steps.iter().flat_map(|s| &s.names).map(String::as_str).collect();
            format!("- {} ({}): {}", o.id, o.data.says.trim(), quote(&names.join("; "), NAMES_CHARS))
        })
        .collect();
    if !names.is_empty() {
        let _ = write!(
            s,
            "\n\n## Other tests do a part of the same\n\nThey are kept, and builders follow their names:\n\n{}\n\nWhere this \
             test does the same thing, it uses the same pages, fields, buttons and addresses. Send it back if it names \
             another one for the same thing.",
            names.join("\n")
        );
    }
    s
}

/// What in `more` is another way to build or start what the plan's own recipe, `now`, has already.
pub(super) fn second_way(now: &Recipe, more: &Recipe) -> Vec<String> {
    let (have, given) = (items(now), items(more));
    let changed = |(name, value): &(&String, &String)| have.get(*name).is_some_and(|old| old != *value);
    let mut wrong: Vec<String> = given
        .iter()
        .filter(changed)
        .map(|(name, _)| {
            format!(
                "`recipe.json` changes {name}, which the plan decided and everybody goes by: leave it out. If the outcome \
                 cannot work that way, call `finish` with `blocked` and say why"
            )
        })
        .collect();
    let command = |start: &str| start.split_whitespace().filter(|w| *w != "exec").collect::<Vec<_>>().join(" ");
    for new in more.start.iter().filter(|new| !now.start.iter().any(|old| old.name == new.name)) {
        if let Some(old) = now.start.iter().find(|old| command(&old.start) == command(&new.start)) {
            wrong.push(format!("`recipe.json` starts `{}` a second time as `{}`: leave that out", old.name, new.name));
        }
    }
    wrong
}

#[cfg(test)]
mod tests {
    use super::super::Service;
    use super::*;
    use andaime_store::{OutcomeData, OutcomeState, OutcomeStep};

    fn row(id: &str, rank: i64, needs: &[&str]) -> OutcomeRow {
        let step =
            OutcomeStep { says: "it is so".into(), names: vec![format!("Page /{id}")], ..OutcomeStep::default() };
        OutcomeRow {
            project: "p".into(),
            id: id.into(),
            rank,
            state: OutcomeState::Active,
            why: String::new(),
            data: OutcomeData {
                says: format!("{id} works"),
                needs: needs.iter().map(|n| (*n).to_owned()).collect(),
                steps: vec![step],
                ..OutcomeData::default()
            },
            best: 0,
            approach: 1,
            mark_at: 0,
            updated_at: 0,
        }
    }

    fn test(id: &str, rank: i64, needs: &[&str]) -> Test {
        (row(id, rank, needs), Proof::default())
    }

    fn service(name: &str, start: &str) -> Service {
        Service { name: name.into(), start: start.into(), ready: "true".into() }
    }

    fn recipe() -> Recipe {
        Recipe {
            build: "make".into(),
            env: BTreeMap::from([("PORT".to_owned(), "8080".to_owned())]),
            start: vec![service("app", "exec sh ./start.sh")],
            ..Recipe::default()
        }
    }

    #[test]
    fn a_need_is_agreed_on_with_the_first_test_that_has_it() {
        let ids = |row: &OutcomeRow, others: &[Test]| kin(row, others);
        let chat = row("A5", 5, &["A1:1"]);
        assert_eq!(ids(&chat, &[test("A9", 9, &[])]), Vec::<String>::new(), "that one has nothing to do with it");
        assert_eq!(ids(&chat, &[test("A9", 9, &["A1"]), test("A7", 7, &["A1:2"])]), ["A7"]);
        assert_eq!(ids(&chat, &[test("A7", 7, &["A1"]), test("A1", 1, &[])]), ["A1"]);
        assert_eq!(ids(&row("A1", 1, &[]), &[test("A7", 7, &["A1"])]), ["A7"], "it signs up already");

        // Once told of one, the writer is not told of the next that does the same.
        let mut given = Given::of(None, &[]);
        let new = |given: &Given, others: &[Test]| given.news(&chat, None, None, others).tests;
        assert_eq!(new(&given, &[test("A7", 7, &["A1"])]), ["A7"]);
        given.tests.insert("A7".into());
        assert_eq!(new(&given, &[test("A7", 7, &["A1"]), test("A1", 1, &[]), test("A6", 6, &["A1"])]), [""; 0]);
        let first = Given::of(None, &["A7".into()]);
        let news = first.news(&row("A1", 1, &[]), None, None, &[test("A7", 7, &["A1"]), test("A8", 8, &["A1"])]);
        assert_eq!(news, News::default());
    }

    #[test]
    fn what_two_bring_to_the_recipe_fits_together_or_is_told_by_name() {
        let given = Given::of(Some(&recipe()), &[]);
        let one = row("A5", 5, &[]);
        assert_eq!(given.news(&one, Some(&recipe()), None, &[]), News::default());
        let mut now = recipe();
        now.stand_ins.push(service("mail", "python3 \"$PROOF/mail.py\""));
        now.env.insert("MAIL_URL".into(), "http://127.0.0.1:8910".into());
        now.files.insert("mail.py".into(), "serve()\n".into());
        let mine =
            |url: &str| Recipe { env: BTreeMap::from([("MAIL_URL".to_owned(), url.to_owned())]), ..Recipe::default() };
        let news = given.news(&one, Some(&now), Some(&mine("http://127.0.0.1:8910")), &[]);
        assert!(!news.weighs && news.told.contains("The recipe has the stand-in `mail`"), "{news:?}");
        assert!(news.told.contains("the file `mail.py`: in `given/stand-ins/`"), "{news:?}");
        let news = given.news(&one, Some(&now), Some(&mine("http://127.0.0.1:9999")), &[]);
        assert!(news.weighs && news.told.contains("something else about the setting `MAIL_URL`"), "{news:?}");
        assert!(!news.told.contains("PORT"), "it knows that");
        assert_eq!(Given::of(Some(&now), &[]).news(&one, Some(&now), Some(&mine("x")), &[]), News::default());
    }

    #[test]
    fn no_test_gives_the_product_a_second_way_to_start() {
        let more = |more: Recipe| second_way(&recipe(), &more).join("\n");
        assert_eq!(more(Recipe { stand_ins: vec![service("pay", "x")], ..Recipe::default() }), "");
        assert_eq!(more(Recipe { start: vec![service("worker", "sh ./worker.sh")], ..Recipe::default() }), "");
        assert_eq!(more(recipe()), "", "the same is no other way");
        assert!(more(Recipe { build: "npm i".into(), ..Recipe::default() }).contains("changes the build"));
        let other = Recipe { start: vec![service("app", "node .")], ..Recipe::default() };
        assert!(more(other).contains("changes the program `app`"));
        let port = Recipe { env: BTreeMap::from([("PORT".into(), "3000".into())]), ..Recipe::default() };
        assert!(more(port).contains("changes the setting `PORT`"));
        let twice = Recipe { start: vec![service("server", "sh ./start.sh")], ..Recipe::default() };
        assert!(more(twice).contains("starts `app` a second time as `server`"));

        let worker = Recipe { start: vec![service("worker", "sh ./worker.sh")], ..Recipe::default() };
        assert!(for_reviewer(Some(&recipe()), &worker, &[]).contains("This test adds `worker`"));
        assert_eq!(for_reviewer(None, &worker, &[]), "");
        let other = row("A7", 7, &[]);
        assert!(for_reviewer(None, &Recipe::default(), &[&other]).contains("- A7 (A7 works): \"Page /A7\""));
    }
}
