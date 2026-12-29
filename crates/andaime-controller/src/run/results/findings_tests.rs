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
    let read =
        Findings::read(&[("a.jsonl".into(), Err("it is too long".into())), ("b.jsonl".into(), Ok(vec![0xff]))], NOW);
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
    assert_eq!(p.groups, [Choice { name: "Routers".into(), count: 3 }, Choice { name: "Cameras".into(), count: 1 }]);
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
