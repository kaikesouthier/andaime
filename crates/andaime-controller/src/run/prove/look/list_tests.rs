//! The checks of a list, with the briefs of three projects that have nothing in common.

use super::super::passages::Passages;
use super::*;
use crate::run::prove::MAX_OUTCOMES;
use andaime_store::OutcomeStep;
use serde_json::Value;

const BRIEFS: [(&str, &str, &str); 3] = [
    ("shop", include_str!("briefs/shop.md"), include_str!("briefs/shop.json")),
    ("tool", include_str!("briefs/tool.md"), include_str!("briefs/tool.json")),
    ("firmware", include_str!("briefs/firmware.md"), include_str!("briefs/firmware.json")),
];

/// The files a writer of one of those lists has in its folder.
pub(in crate::run::prove) fn files_of(name: &str) -> BTreeMap<String, String> {
    let (_, _, list) = BRIEFS.into_iter().find(|(n, ..)| *n == name).unwrap();
    let all: Value = serde_json::from_str(list).unwrap();
    let outcomes = all["outcomes"].as_object().unwrap().iter();
    let mut files: BTreeMap<String, String> =
        outcomes.map(|(id, body)| (format!("{OUTCOMES}{id}.json"), body.to_string())).collect();
    files.insert(REST.to_owned(), all["rest"].to_string());
    files
}

pub(in crate::run::prove) fn brief_of(name: &str) -> &'static str {
    BRIEFS.into_iter().find(|(n, ..)| *n == name).unwrap().1
}

fn bytes(files: &BTreeMap<String, String>) -> BTreeMap<String, Vec<u8>> {
    files.iter().map(|(name, text)| (name.clone(), text.clone().into_bytes())).collect()
}

fn list_of(name: &str) -> List {
    List::read(&bytes(&files_of(name))).unwrap()
}

/// What is said about the list for `name` after `change`.
fn said(name: &str, change: impl FnOnce(&mut List)) -> String {
    let mut list = list_of(name);
    change(&mut list);
    list.items.sort_by(|a, b| (a.rank, &a.id).cmp(&(b.rank, &b.id)));
    list.faults(&Passages::of(brief_of(name)), None).join("\n")
}

fn item<'a>(list: &'a mut List, id: &str) -> &'a mut Item {
    list.items.iter_mut().find(|i| i.id == id).unwrap()
}

#[test]
fn the_lists_of_three_unlike_projects_have_no_fault() {
    for (name, brief, _) in BRIEFS {
        let list = list_of(name);
        let passages = Passages::of(brief);
        assert_eq!(list.faults(&passages, None), Vec::<String>::new(), "{name}: {}", passages.numbered);
        // What another agent finds in its folder is the same list.
        assert_eq!(List::read(&bytes(&list.files())).unwrap(), list, "{name}");
    }
}

#[test]
fn a_quote_stands_in_the_brief_word_for_word_and_in_the_named_lines() {
    let quote = |quote: &str| said("shop", |l| item(l, "GUARD").data.source = quote.into());
    assert_eq!(quote("Nobody else gets **into**\n this part"), "", "marks and line ends do not count");
    assert!(quote("Nobody else may enter").contains("`GUARD`: the quote \"Nobody else may enter\" does not stand"));
    assert!(quote("Coupons can come later").contains("stands in line 15, which `from` does not name"));
    assert!(quote("this").contains("too short"));
    assert!(quote("").contains("`quotes` is empty"));
}

#[test]
fn every_line_leads_to_something_or_is_set_aside_with_a_reason() {
    let none = said("firmware", |l| l.items.retain(|i| i.id != "STAYS"));
    assert!(
        none.contains("nothing comes of the lines 10-11 of the brief (the first says \"Images never leave"),
        "{none}"
    );
    let aside = |lines: &[usize], why: &str| {
        let aside = Aside { lines: lines.iter().copied().collect(), why: why.into() };
        said("firmware", |l| {
            l.items.retain(|i| i.id != "STAYS");
            l.aside.push(aside);
        })
    };
    assert_eq!(aside(&[10, 11], "They see to it themselves"), "");
    assert!(aside(&[10, 11], "no").contains("`aside` 10-11: it needs `lines` and `why`"));
    assert!(aside(&[10, 11, 99], "They see to it").contains("the brief has the lines 1 to 12, not 99"));
    let nowhere = said("firmware", |l| item(l, "STAYS").from.clear());
    assert!(nowhere.contains("what nobody asked for is no outcome"), "{nowhere}");
}

#[test]
fn ids_kinds_steps_and_needs_are_checked_for_every_outcome_at_once() {
    let said = said("tool", |l| {
        item(l, "FORM").data.kind = "feature".into();
        item(l, "SAFE").data.steps.truncate(1);
        item(l, "FAST").data.needs = vec!["SPEED".into()];
        let step = OutcomeStep { says: "x".into(), ..OutcomeStep::default() };
        item(l, "FIND").data.steps.resize(11, step);
        item(l, "FIND").id = "find all".into();
    });
    for part in [
        "`FORM`: `kind` must be journey",
        "`SAFE`: 1 steps; it needs 2 to 10",
        "`FAST`: it needs `SPEED`, which is no other outcome",
        "`find all`: an outcome's id is 1 to 24 letters",
        "`find all`: 11 steps; it needs 2 to 10",
        "`find all`: two of its steps say the same",
        "`FORM`: it needs `FIND`, which is no other outcome",
    ] {
        assert!(said.contains(part), "{part}\n---\n{said}");
    }
}

#[test]
fn nothing_needs_itself_or_what_comes_later_or_the_owners_yes() {
    let circle = said("shop", |l| item(l, "ADMIN").data.needs = vec!["SEND".into()]);
    assert!(circle.contains("`ADMIN`: it needs itself in the end: ADMIN needs SEND needs BUY needs ADMIN"), "{circle}");
    assert!(circle.contains("`ADMIN`: it needs `SEND`, which has a later rank"), "{circle}");
    let itself = said("shop", |l| item(l, "BUY").data.needs = vec!["BUY".into()]);
    assert!(itself.contains("`BUY`: it needs `BUY`, which is no other outcome"), "{itself}");
    let yes = said("shop", |l| {
        item(l, "LOOKS").rank = 2;
        item(l, "ADMIN").rank = 3;
        item(l, "GUARD").rank = 8;
        item(l, "ADMIN").data.needs = vec!["LOOKS".into()];
    });
    assert_eq!(yes, "`ADMIN`: it needs `LOOKS`, which only the owner can say yes to: nothing waits for that");
}

#[test]
fn the_first_outcome_is_the_thinnest_that_shows_that_the_whole_product_stands() {
    let first = said("shop", |l| {
        let first = item(l, "OPEN");
        first.data.needs = vec!["LOOKS".into()];
        first.data.stand_ins = vec!["mail".into()];
        first.data.kind = "measure".into();
        first.data.steps.iter_mut().for_each(|s| s.after_restart = false);
        let more = (0..3).map(|n| OutcomeStep { says: format!("page {n}"), ..OutcomeStep::default() });
        first.data.steps.extend(more);
    });
    for part in ["it needs nothing", "it is a `journey`", "at most 5 steps", "no outside service", "`after_restart`"] {
        assert!(first.contains(&format!("`OPEN` comes first: {part}")) || first.contains(part), "{part}\n---\n{first}");
    }
}

#[test]
fn what_only_an_insider_could_check_is_no_outcome() {
    let inside = said("shop", |l| {
        let clean = Item {
            id: "CLEAN".into(),
            rank: 8,
            from: [13].into(),
            data: OutcomeData {
                says: "The code is clean".into(),
                kind: "guard".into(),
                source: "The code should be clean.".into(),
                steps: ["Every part has unit tests", "Nothing is left over"]
                    .map(|says| OutcomeStep { says: says.into(), ..OutcomeStep::default() })
                    .into(),
                ..OutcomeData::default()
            },
        };
        l.items.push(clean);
    });
    assert_eq!(inside.matches("only an insider could check").count(), 1, "{inside}");
    assert!(inside.starts_with("`CLEAN`: \"code is clean\""), "{inside}");
    assert_eq!(super::item::inside("It prints the Unit Tests it found"), Some("unit tests"));
    assert_eq!(super::item::inside("The exit code is 1 and the unit testing"), None);
}

#[test]
fn the_same_thing_twice_and_too_many_things_are_said() {
    let twice = said("tool", |l| {
        let mut more = item(l, "FORM").clone();
        more.id = "form".into();
        l.items.push(more);
    });
    for part in ["the same id but for capital letters", "`FORM` says the same", "`FORM` has the rank 2 too"] {
        assert!(twice.contains(part), "{part}\n---\n{twice}");
    }
    let many = said("tool", |l| {
        for n in 5..=MAX_OUTCOMES + 1 {
            let mut more = item(l, "FAST").clone();
            (more.id, more.rank) = (format!("O{n}"), i64::try_from(n).unwrap());
            more.data.says = format!("Outcome {n}");
            l.items.push(more);
        }
    });
    assert_eq!(many, "41 outcomes; at most 40: put together what one person does in one go");
}

#[test]
fn a_question_says_what_holds_until_it_is_answered_and_what_it_touches() {
    let said = |change: fn(&mut Question)| said("firmware", |l| change(&mut l.questions[0]));
    assert!(said(|q| q.options.truncate(1)).contains("the one that holds until then first"));
    assert!(said(|q| q.options[1].label = q.options[0].label.clone()).contains("2 or 3 different answers"));
    assert!(said(|q| q.outcomes = vec!["UNPACK".into()]).contains("`outcomes` names the outcomes that change"));
    assert!(said(|q| q.asks = "Formats".into()).contains("ends with `?`"));
    let lines = said(|q| q.lines.clear());
    assert!(lines.contains("`lines` names no line") && lines.contains("nothing comes of the lines 12"), "{lines}");
    let mut list = list_of("firmware");
    let one = list.questions[0].clone();
    assert_eq!(
        one.with(&one.options[0].label, false),
        "Which image formats besides squashfs? Until the owner says otherwise: Only squashfs"
    );
    list.questions = vec![one; MAX_QUESTIONS + 1];
    let many = list.faults(&Passages::of(brief_of("firmware")), None).join("\n");
    assert!(many.contains("7 questions; at most 6") && many.contains("it is asked twice"), "{many}");
}

#[test]
fn files_that_cannot_be_read_are_all_named() {
    let read = |files: &[(&str, &str)]| {
        let files = files.iter().map(|(n, t)| ((*n).to_owned(), t.as_bytes().to_vec())).collect();
        List::read(&files).unwrap_err().join("\n")
    };
    assert!(read(&[("notes.md", "x")]).contains("there is no outcome yet"));
    let bad = read(&[
        ("outcomes/A.json", "{"),
        ("outcomes/B.json", r#"{"title": "x"}"#),
        ("outcomes/C.json", r#"{"from": ["5-3", 0, "x"]}"#),
        ("outcomes/D.txt", ""),
        ("rest.json", "{"),
    ]);
    for part in
        ["`outcomes/A.json` cannot be read", "unknown field `title`", "`C`: a line is a number", "`outcomes/D.txt`"]
    {
        assert!(bad.contains(part), "{part}\n---\n{bad}");
    }
    assert!(bad.contains("`rest.json` cannot be read"), "{bad}");
}

#[test]
fn an_outcome_goes_with_its_words_or_with_a_reason() {
    let list = list_of("tool");
    let brief = brief_of("tool").replace("Linux only.", "BSD only.");
    let (passages, files) = (Passages::of(&brief), list.files());
    let outcomes: BTreeMap<_, _> = list.items.iter().map(|i| (i.id.clone(), i.data.clone())).collect();
    // The owner changed another part of the line that `FORM` comes from.
    let now = Now { outcomes, files, touched: ["FORM".to_owned()].into(), fresh: [9].into(), ..Now::default() };
    let without = |id: &str, lines: &[usize], gone: &[(&str, &str)]| {
        let mut list = list.clone();
        list.items.retain(|i| i.id != id);
        list.aside.push(Aside { lines: lines.iter().copied().collect(), why: "Another one has it".into() });
        list.gone = gone.iter().map(|(id, why)| Gone { id: (*id).into(), why: (*why).into() }).collect();
        list.faults(&passages, Some(&now)).join("\n")
    };
    let form = without("FORM", &[2, 7, 8], &[]);
    assert!(form.starts_with("`FORM` is gone, but the owner still asks for it: \"one path per line"), "{form}");
    assert!(form.contains("```json") && form.contains("\"rank\": 2"), "its writer gets the file back: {form}");
    assert!(without("FAST", &[7], &[]).starts_with("`FAST` is gone"), "nothing it rests on has changed");
    assert_eq!(without("FAST", &[7], &[("FAST", "FIND says how fast it is")]), "");
    assert!(without("FAST", &[7], &[("FAST", "no")]).contains("`FAST` needs a `why`"));
    assert!(without("", &[], &[("FAST", "It is there")]).contains("`FAST`, which is on the list"));
    assert!(without("", &[], &[("SLOW", "It never was")]).contains("`SLOW`, which was not on the list"));
    // The words of `FORM` are gone too.
    let other = Passages::of(&brief.replace("one path per line, groups separated by an empty line", "as JSON"));
    let mut less = list.clone();
    less.items.retain(|i| i.id != "FORM");
    assert!(!less.faults(&other, Some(&now)).join("\n").contains("is gone"));
}

#[test]
fn only_what_rests_on_a_changed_line_may_change_later() {
    let brief = brief_of("tool").replace("Links are not followed.", "Links are followed once.");
    let passages = Passages::of(&brief);
    let outcomes = list_of("tool").items.into_iter().map(|i| (i.id, i.data)).collect();
    let now = Now { outcomes, touched: ["SAFE".to_owned()].into(), fresh: [6].into(), ..Now::default() };
    let faults = |change: fn(&mut List)| {
        let mut list = list_of("tool");
        item(&mut list, "SAFE").data.source = "It must never delete anything by itself.".into();
        item(&mut list, "SAFE").data.steps[3].says = "What a link points to is listed once".into();
        change(&mut list);
        list.faults(&passages, Some(&now)).join("\n")
    };
    assert_eq!(faults(|_| {}), "");
    let other = faults(|l| item(l, "FORM").data.steps[0].says = "It prints JSON".into());
    assert!(other.starts_with("`FORM`: nothing it rests on has changed"), "{other}");
    // A new line that says something about it is a reason.
    assert_eq!(
        faults(|l| {
            item(l, "FORM").data.steps[0].says = "A link is printed with what it points to".into();
            item(l, "FORM").from.insert(6);
        }),
        ""
    );
    // What the owner made by hand names no line, and stays.
    let mut own = list_of("tool");
    let first = item(&mut own, "FAST");
    (first.from, first.data.source) = (BTreeSet::new(), String::new());
    item(&mut own, "SAFE").data.source = "It must never delete anything by itself.".into();
    let settled = Now { settled: [7].into(), ..now.clone() };
    assert_eq!(own.faults(&passages, Some(&settled)), Vec::<String>::new());
    // Nor is their first one as thin as the machine would make it. A new one that goes before it is.
    let mut thick = own.items[0].clone();
    thick
        .data
        .steps
        .extend((1..=6).map(|n| OutcomeStep { says: format!("It does thing {n} too"), ..Default::default() }));
    thick.data.steps.iter_mut().for_each(|s| s.after_restart = false);
    let mut with = settled.clone();
    with.outcomes.insert(thick.id.clone(), thick.data.clone());
    own.items[0] = thick.clone();
    assert_eq!(own.faults(&passages, Some(&with)), Vec::<String>::new());
    with.outcomes.remove(&thick.id);
    assert!(own.faults(&passages, Some(&with)).join("\n").contains("at most 5 steps"));
    let decided = Now { decided: vec!["Really?".into()], ..now };
    own.questions = vec![Question { asks: "Really?".into(), ..Question::default() }];
    assert!(own.faults(&passages, Some(&decided)).join("\n").contains("the owner has answered it"));
}
