use super::*;
use serde_json::{Map, Value, json};

/// `text` as [`merge`] makes it, or a conflict.
fn merged(base: &str, ours: &str, theirs: &str) -> Option<String> {
    merge(Some(base), ours, theirs)
}

#[test]
fn keys_both_sides_added_at_the_same_place_are_all_there() {
    let base = "{\n  \"home\": \"Home\",\n  \"exit\": \"Exit\"\n}\n";
    let ours = "{\n  \"home\": \"Home\",\n  \"exit\": \"Exit\",\n  \"dns\": \"DNS\"\n}\n";
    let theirs = "{\n  \"home\": \"Home\",\n  \"exit\": \"Exit\",\n  \"mail\": \"Mail\",\n  \"menu\": {\n    \"open\": \"Open\"\n  }\n}\n";
    assert_eq!(
        merged(base, ours, theirs).unwrap(),
        "{\n  \"home\": \"Home\",\n  \"exit\": \"Exit\",\n  \"mail\": \"Mail\",\n  \"menu\": {\n    \"open\": \"Open\"\n  },\n  \"dns\": \"DNS\"\n}\n"
    );
    // In the middle and at the start, and what one side removed is gone.
    let ours = "{\n  \"a\": 1,\n  \"home\": \"Home\"\n}\n";
    let theirs = "{\n  \"b\": 2,\n  \"home\": \"Home\",\n  \"c\": 3,\n  \"exit\": \"Exit\"\n}\n";
    let both = "{\n  \"b\": 2,\n  \"a\": 1,\n  \"home\": \"Home\",\n  \"c\": 3\n}\n";
    assert_eq!(merged(base, ours, theirs).unwrap(), both);
}

#[test]
fn objects_are_merged_at_every_depth_also_one_that_both_added() {
    let base = r#"{"en": {"nav": {"home": "Home"}}}"#;
    let ours = r#"{"en": {"nav": {"home": "Start"}, "dns": {"title": "DNS"}}}"#;
    let theirs = r#"{"en": {"nav": {"home": "Home", "back": "Back"}, "dns": {"title": "DNS", "add": "Add"}}}"#;
    assert_eq!(
        merged(base, ours, theirs).unwrap(),
        r#"{"en": {"nav": {"home": "Start", "back": "Back"}, "dns": {"title": "DNS", "add": "Add"}}}"#
    );
    // A file that both sides made.
    assert_eq!(merge(None, "{\"a\": 1}\n", "{\"b\": 2}\n").unwrap(), "{\"b\": 2, \"a\": 1}\n");
    assert_eq!(merge(None, "{\"a\": 1}", "{\"a\": 2}"), None);
}

#[test]
fn what_is_for_somebody_to_decide_stays_a_conflict() {
    for (base, ours, theirs, why) in [
        (r#"{"a": 1}"#, r#"{"a": 2}"#, r#"{"a": 3}"#, "two changes of one value"),
        (r#"{"a": 1}"#, r#"{"a": 1, "b": 1}"#, r#"{"a": 1, "b": 2}"#, "one key with two values"),
        (r#"{"a": 1, "b": 1}"#, r#"{"a": 1}"#, r#"{"a": 1, "b": 2}"#, "removed and changed"),
        (r#"{"a": 1, "b": 1}"#, r#"{"a": 1, "b": 2}"#, r#"{"a": 1}"#, "changed and removed"),
        (r#"{"a": {"b": 1}}"#, r#"{"a": {"b": 1, "c": 1}}"#, "{}", "added to what is removed"),
        (r#"{"a": 1}"#, r#"{"a": {}}"#, r#"{"a": []}"#, "two kinds"),
        (r#"{"a": 1}"#, r#"{"a": 1.0}"#, r#"{"a": 1.00}"#, "numbers are what is written"),
        (r#"{"a": 1, "b": 2}"#, r#"{"a": 1, "b": 3}"#, r#"{"b": 2, "a": 1}"#, "theirs has another order"),
        (r#"{"a": 1}"#, r#"{"a": 1, "b": 1, "b": 2}"#, r#"{"a": 2}"#, "a key is there twice"),
        (r#"{"a": 1}"#, r#"{"a": 1, "b": 1, "b": 1, "b": 2}"#, r#"{"a": 2}"#, "a key is there three times"),
        (r#"{"a": 1}"#, r#"{"a": 1, "b": 1, "\u0062": 2}"#, r#"{"a": 2}"#, "a key is there twice, once escaped"),
        (r#"{"a": 1}"#, "{\"a\": 1, // one\n\"b\": 1}", r#"{"a": 2}"#, "a comment"),
        (r#"{"a": 1}"#, r#"{"a": 1, "b": 1,}"#, r#"{"a": 2}"#, "a comma at the end"),
        (r#"{"a": 1}"#, "\u{feff}{\"a\": 1, \"b\": 1}", r#"{"a": 2}"#, "a byte order mark"),
        ("<<<<<<< a\n{}\n", r#"{"b": 1}"#, r#"{"a": 2}"#, "a base that is a conflict itself"),
        ("[1]", "[1, 2]", "[1, 3]", "not a list of strings"),
    ] {
        assert_eq!(merged(base, ours, theirs), None, "{why}");
    }
    let deep = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
    let with = |key: &str| format!("{{\"{key}\": 1, \"deep\": {}}}", deep(5_000));
    assert_eq!(merged(&with("a"), &with("b"), &with("c")), None, "too deep");
}

#[test]
fn a_key_that_is_there_twice_with_one_value_is_one() {
    let base = "{\n  \"a\": \"1\"\n}\n";
    let ours = "{\n  \"a\": \"1\",\n  \"b\": \"2\",\n  \"c\": {\"x\": 1, \"x\": 1},\n  \"b\": \"2\"\n}\n";
    let theirs = "{\n  \"a\": \"1\",\n  \"d\": \"4\",\n  \"\\u0064\": \"4\"\n}\n";
    for (ours, theirs, order) in [(ours, theirs, ["a", "d", "b", "c"]), (theirs, ours, ["a", "b", "c", "d"])] {
        let merged = merge(Some(base), ours, theirs).unwrap();
        let read: serde_json::Map<String, Value> = serde_json::from_str(&merged).unwrap();
        assert_eq!(Value::Object(read), json!({"a": "1", "b": "2", "c": {"x": 1}, "d": "4"}), "{merged}");
        let lines: Vec<&str> = merged.lines().filter_map(|l| l.trim().strip_prefix('"')?.split('"').next()).collect();
        assert_eq!(lines, order, "each once, in its own line: {merged}");
        assert!(merged.ends_with("\n}\n"), "{merged}");
    }
    let text = r#"{"b": 1, "b": 1}"#;
    assert_eq!(merge(None, text, r#"{"c": 1}"#).as_deref(), Some(r#"{"c": 1, "b": 1}"#));
}

#[test]
fn an_array_takes_what_both_sides_appended_only_where_it_is_a_list() {
    let base = "{\n  \"include\": [\n    \"src\"\n  ]\n}\n";
    let ours = "{\n  \"include\": [\n    \"src\",\n    \"tests\"\n  ]\n}\n";
    let theirs = "{\n  \"include\": [\n    \"src\",\n    \"e2e\",\n    \"types\"\n  ]\n}\n";
    assert_eq!(
        merged(base, ours, theirs).unwrap(),
        "{\n  \"include\": [\n    \"src\",\n    \"tests\",\n    \"e2e\",\n    \"types\"\n  ]\n}\n"
    );
    assert_eq!(merged(r#"["a"]"#, r#"["a", "b"]"#, r#"["a", "c"]"#).unwrap(), r#"["a", "b", "c"]"#);
    assert_eq!(merged(r#"["a"]"#, r#"["a", "b"]"#, r#"["a", "b"]"#).unwrap(), r#"["a", "b"]"#);
    for (base, ours, theirs, why) in [
        (r#"["a", "b"]"#, r#"["a", "b", "c"]"#, r#"["b"]"#, "one removed"),
        (r#"["a", "b"]"#, r#"["a", "b", "c"]"#, r#"["b", "a", "d"]"#, "one sorted"),
        (r#"["a"]"#, r#"["a", "--port", "80"]"#, r#"["a", "--port", "81"]"#, "a string that both have"),
        (r#"["a"]"#, r#"["a", "b", "b"]"#, r#"["a", "c"]"#, "a string that is there twice"),
        (r"[]", r#"["fast"]"#, r#"["slow"]"#, "nothing shows that it is a list"),
        (r#"[{"idx": 0}]"#, r#"[{"idx": 0}, {"idx": 1}]"#, r#"[{"idx": 0}, {"idx": 1, "a": 1}]"#, "a journal"),
    ] {
        assert_eq!(merged(base, ours, theirs), None, "{why}");
    }
}

#[test]
fn every_piece_keeps_its_text() {
    // Escapes, digits and inline arrays as they were, on both sides.
    let base = "{\n  \"a\": \"caf\\u00e9\",\n  \"n\": 1\n}\n";
    let ours = "{\n  \"a\": \"caf\\u00e9\",\n  \"n\": 1,\n  \"o\": [1,2,  3]\n}\n";
    let theirs =
        "{\n  \"a\": \"caf\\u00e9\",\n  \"n\": 12345678901234567890.10,\n  \"t\": \"n\\u00e3o, n\u{e3}o \\/\"\n}\n";
    assert_eq!(
        merged(base, ours, theirs).unwrap(),
        "{\n  \"a\": \"caf\\u00e9\",\n  \"n\": 12345678901234567890.10,\n  \"t\": \"n\\u00e3o, n\u{e3}o \\/\",\n  \"o\": [1,2,  3]\n}\n"
    );
    // The same letter written in two ways is no change.
    let plain = "{\n  \"a\": \"caf\u{e9}\",\n  \"n\": 2\n}\n";
    assert_eq!(merged(base, plain, ours).unwrap(), "{\n  \"a\": \"caf\u{e9}\",\n  \"n\": 2,\n  \"o\": [1,2,  3]\n}\n");
    assert_eq!(
        merged(r#"{"caf\u00e9": 1}"#, "{\"caf\u{e9}\": 2}", r#"{"caf\u00e9": 1, "b": 1}"#).unwrap(),
        "{\"caf\u{e9}\": 2, \"b\": 1}"
    );
}

#[test]
fn what_theirs_adds_is_written_as_ours_is() {
    // Windows line ends and tabs against two spaces.
    let base = "{\r\n\t\"a\": {\r\n\t\t\"b\": 1\r\n\t}\r\n}\r\n";
    let ours = "{\r\n\t\"a\": {\r\n\t\t\"b\": 1,\r\n\t\t\"c\": 2\r\n\t}\r\n}\r\n";
    let theirs = "{\n  \"a\": {\n    \"b\": 1,\n    \"d\": {\n      \"e\": [\n        3\n      ],\n      \"f\": {}\n    }\n  }\n}\n";
    assert_eq!(
        merged(base, ours, theirs).unwrap(),
        "{\r\n\t\"a\": {\r\n\t\t\"b\": 1,\r\n\t\t\"d\": {\r\n\t\t\t\"e\": [\r\n\t\t\t\t3\r\n\t\t\t],\r\n\t\t\t\"f\": {}\r\n\t\t},\r\n\t\t\"c\": 2\r\n\t}\r\n}\r\n"
    );
    // All on one line, with and without spaces.
    let lines = "{\n  \"a\": 1,\n  \"b\": {\n    \"c\": [\n      1\n    ]\n  }\n}\n";
    assert_eq!(merged("{\"a\":1}", "{\"a\":1,\"z\":0}", lines).unwrap(), "{\"a\":1,\"b\":{\"c\": [1]},\"z\":0}\n");
    assert_eq!(merged("{\"a\": 1}", "{\"a\": 2}", "{\"b\": 0, \"a\": 1}").unwrap(), "{\"b\": 0, \"a\": 2}");
    // Empty lines between groups stay where they are, and are not made more.
    let groups = "{\n  \"a\": 1,\n\n  \"b\": 1\n}";
    assert_eq!(
        merged(
            groups,
            "{\n  \"a\": 2,\n\n  \"b\": 1\n}",
            "{\n  \"a\": 1,\n  \"c\": 1,\n\n  \"b\": 1,\n\n  \"d\": 1\n}"
        )
        .unwrap(),
        "{\n  \"a\": 2,\n  \"c\": 1,\n\n  \"b\": 1,\n  \"d\": 1\n}"
    );
}

#[test]
fn empty_objects_are_filled_and_emptied() {
    let base = "{\n  \"a\": {},\n  \"b\": 1\n}\n";
    let ours = "{\n  \"a\": {},\n  \"b\": 2\n}\n";
    let theirs = "{\n  \"a\": {\n    \"c\": 1\n  },\n  \"b\": 1\n}\n";
    assert_eq!(merged(base, ours, theirs).unwrap(), "{\n  \"a\": {\n    \"c\": 1\n  },\n  \"b\": 2\n}\n");
    assert_eq!(merged(theirs, "{\n  \"a\": {\n    \"c\": 1\n  },\n  \"b\": 2\n}\n", base).unwrap(), ours);
    assert_eq!(merged("{\"a\": 1, \"b\": 1}", "{\"a\": 1}", "{\"b\": 1}").unwrap(), "{}");
    assert_eq!(
        merged("{}", "{\n    \"a\": 1\n}\n", "{\n  \"b\": 1\n}").unwrap(),
        "{\n    \"b\": 1,\n    \"a\": 1\n}\n"
    );
    assert_eq!(merge(None, "{ }\n", "{\n  \"b\": 1\n}\n").unwrap(), "{\n  \"b\": 1\n}\n");
}

#[test]
fn the_end_of_the_file_is_merged_too() {
    let (base, ours) = ("{\"a\": 1}", "{\"a\": 1, \"b\": 1}");
    assert_eq!(merged(base, ours, "{\"a\": 2}").unwrap(), "{\"a\": 2, \"b\": 1}");
    assert_eq!(merged(base, ours, "{\"a\": 2}\n").unwrap(), "{\"a\": 2, \"b\": 1}\n");
    assert_eq!(merged("{\"a\": 1}\n", ours, "{\"a\": 2}\n").unwrap(), "{\"a\": 2, \"b\": 1}");
}

/// Numbers that look like chance and are the same in every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % sides
    }

    fn value(&mut self, depth: u64) -> Value {
        match self.roll(if depth < 3 { 7 } else { 4 }) {
            0 => json!(self.roll(5)),
            1 => json!(self.roll(2) == 0),
            2 => json!(format!("t\u{e9}xt {}", self.roll(5))),
            3 => Value::Null,
            4 => (0..self.roll(3)).map(|n| json!(format!("item {n}"))).collect(),
            _ => Value::Object((0..self.roll(6)).map(|_| (self.name(), self.value(depth + 1))).collect()),
        }
    }

    fn name(&mut self) -> String {
        format!("k{}", self.roll(12))
    }

    /// `map` with a few of its keys changed, removed or added, at any depth.
    fn change(&mut self, map: &Map<String, Value>) -> Map<String, Value> {
        let mut map = map.clone();
        for _ in 0..self.roll(4) {
            let name = self.name();
            match (self.roll(4), map.get_mut(&name)) {
                (0, Some(_)) => drop(map.remove(&name)),
                (1 | 2, Some(Value::Object(inner))) => *inner = self.change(inner),
                _ => drop(map.insert(name, self.value(1))),
            }
        }
        map
    }

    fn write(&mut self, map: &Map<String, Value>) -> String {
        match self.roll(4) {
            0 => serde_json::to_string(map).unwrap(),
            1 => serde_json::to_string_pretty(map).unwrap().replace('\n', "\r\n"),
            2 => serde_json::to_string_pretty(map).unwrap().replace('\u{e9}', "\\u00e9"),
            _ => format!("{}\n", serde_json::to_string_pretty(map).unwrap()),
        }
    }
}

/// What [`merge`] promises, said of values alone. The keys of these maps are always sorted.
fn model(base: Option<&Value>, ours: Option<&Value>, theirs: Option<&Value>) -> Result<Option<Value>, ()> {
    if ours == theirs || base == theirs {
        return Ok(ours.cloned());
    }
    if base == ours {
        return Ok(theirs.cloned());
    }
    match (base, ours, theirs) {
        (Some(Value::Object(_)) | None, Some(Value::Object(o)), Some(Value::Object(t))) => {
            let mut out = Map::new();
            for key in o.keys().chain(t.keys()) {
                let base = base.and_then(|base| base.get(key));
                if let Some(value) = model(base, o.get(key), t.get(key))? {
                    out.insert(key.clone(), value);
                }
            }
            Ok(Some(Value::Object(out)))
        }
        // The arrays made here are lists of strings, each a longer or shorter one of the same.
        _ => Err(()),
    }
}

#[test]
fn many_files_are_merged_as_their_values_are() {
    let mut dice = Dice(7);
    let (mut solved, mut conflicts) = (0, 0);
    for round in 0..20_000 {
        let base: Map<String, Value> = (0..dice.roll(9)).map(|_| (dice.name(), dice.value(1))).collect();
        let (ours, theirs) = (dice.change(&base), dice.change(&base));
        let [b, o, t] = [&base, &ours, &theirs].map(|map| dice.write(map));
        // A side that changed nothing leaves the other one as it is, to the byte.
        assert_eq!(merged(&b, &b, &t).as_deref(), Some(t.as_str()), "{round}");
        assert_eq!(merged(&b, &o, &b).as_deref(), Some(o.as_str()), "{round}");
        let wanted = model(Some(&json!(base)), Some(&json!(ours)), Some(&json!(theirs)));
        let got = merged(&b, &o, &t);
        let value = got.as_deref().map(|text| serde_json::from_str::<Value>(text).unwrap());
        assert_eq!(value, wanted.clone().ok().flatten(), "{round}\n{b}\n{o}\n{t}\n{got:?}");
        // Nothing of the way ours is written is lost: where theirs changed no value, ours stays.
        if theirs == base && b != o {
            assert_eq!(got.as_deref().map(str::trim_end), Some(o.trim_end()), "{round}");
        }
        if wanted.is_ok() { solved += 1 } else { conflicts += 1 }
    }
    assert!(solved > 5_000 && conflicts > 1_000, "{solved} {conflicts}");
}
