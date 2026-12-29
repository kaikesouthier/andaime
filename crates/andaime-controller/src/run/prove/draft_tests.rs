use super::super::Service;
use super::*;
use andaime_store::{OutcomeData, OutcomeState, OutcomeStep};

fn row() -> OutcomeRow {
    let step = |says: &str| OutcomeStep { says: says.into(), names: vec!["Page /".into()], ..OutcomeStep::default() };
    OutcomeRow {
        project: "p".into(),
        id: "A2".into(),
        rank: 2,
        state: OutcomeState::Active,
        why: String::new(),
        data: OutcomeData {
            says: "They add credit".into(),
            kind: "journey".into(),
            steps: vec![step("they pay"), step("the balance is there")],
            ..OutcomeData::default()
        },
        best: 0,
        approach: 1,
        mark_at: 0,
        updated_at: 0,
    }
}

fn recipe() -> Recipe {
    Recipe {
        build: "true".into(),
        build_secs: 5,
        start: vec![Service { name: "app".into(), start: "run".into(), ready: "true".into() }],
        start_secs: 5,
        ..Recipe::default()
    }
}

fn files(about: &Value) -> BTreeMap<String, Vec<u8>> {
    let pay = json!({
        "stand_ins": [{"name": "pay", "start": "python3 \"$PROOF/pay.py\"", "ready": "true"}],
        "env": {"PAY_URL": "http://127.0.0.1:8910"},
    });
    [
        ("test.json", about.to_string()),
        ("recipe.json", pay.to_string()),
        ("test/a2.py", "import robot\n".into()),
        ("test/__pycache__/a2.pyc", "x".into()),
        ("stand-ins/pay.py", "serve()\n".into()),
        ("pretend/small.py", "serve()\n".into()),
        ("given/robot.py", "old".into()),
    ]
    .into_iter()
    .map(|(name, text)| (name.to_owned(), text.into_bytes()))
    .collect()
}

fn about() -> Value {
    json!({
        "run": "python3 \"$PROOF/a2.py\"",
        "secs": 60,
        "names": [["Page /pay"], []],
        "through": ["app", "pay"],
        "pretend": {
            "start": "python3 \"$PROOF/small.py\"",
            "ready": "true",
            "faults": [
                {"name": "no-page", "step": 1, "says": "there is no page to pay on"},
                {"name": "twice", "step": 2, "says": "a payment counts twice"},
            ],
        },
    })
}

#[test]
fn a_draft_is_read_from_its_folder_and_makes_the_new_recipe() {
    let draft = Draft::read(&files(&about())).unwrap();
    assert_eq!(draft.proof.files.keys().collect::<Vec<_>>(), ["a2.py"]);
    let new = draft.check(&row(), Some(&recipe()), (None, false)).unwrap();
    assert_eq!((new.stand_ins.len(), new.start.len(), new.build.as_str()), (1, 1, "true"));
    assert_eq!(new.files.keys().collect::<Vec<_>>(), ["pay.py"]);

    // What is kept of it is laid out again for the one who mends it, and reads the same.
    let mut row = row();
    for (step, names) in row.data.steps.iter_mut().zip(&draft.names) {
        step.names.clone_from(names);
    }
    let laid = given(Some(&new), &[(row.clone(), draft.proof.clone())], Some((&row, &draft.proof)));
    for name in ["given/robot.py", "given/recipe.json", "given/stand-ins/pay.py", "given/A2/test/a2.py", "test/a2.py"] {
        assert!(laid.contains_key(name), "{name}: {:?}", laid.keys());
    }
    // A copy of what all tests share is not laid out with it, and nobody hands one in again.
    let mut copies = draft.proof.clone();
    copies.files.insert("pay.py".into(), "older()\n".into());
    let again = given(Some(&new), &[], Some((&row, &copies)));
    assert!(!again.contains_key("test/pay.py") && again.contains_key("test/a2.py"), "{:?}", again.keys());
    let copied = Draft { proof: copies, ..Draft::read(&files(&about())).unwrap() };
    let wrong = copied.check(&row, Some(&new), (None, false)).unwrap_err();
    assert!(wrong.len() == 1 && wrong[0].starts_with("`test/pay.py` has the name of a file that all"), "{wrong:?}");
    let bytes = laid.into_iter().map(|(name, text)| (name, text.into_bytes())).collect();
    let again = Draft::read(&bytes).unwrap();
    assert_eq!((&again.proof, &again.names), (&draft.proof, &draft.names));
    assert_eq!(again.check(&row, Some(&new), (None, false)).unwrap(), new);
}

#[test]
fn the_reviewer_finds_each_stand_in_once_and_as_the_test_has_it() {
    let file = |text: &str| (text.split('(').next().unwrap().to_owned() + ".py", text.to_owned());
    let was = Recipe { files: [file("mail(1)"), file("pay(1)")].into(), ..recipe() };
    let own = Recipe { files: [file("pay(2)")].into(), ..Recipe::default() };
    let new = Recipe { files: [file("mail(1)"), file("pay(2)")].into(), build: "make new".into(), ..was };
    let around = around(&new, &own);
    let names: Vec<&str> = around.keys().map(String::as_str).filter(|name| !name.contains("example/")).collect();
    assert_eq!(names, ["given/recipe.json", "given/robot.py", "given/stand-ins/mail.py"]);
    assert!(around["given/recipe.json"].contains("make new"), "{}", around["given/recipe.json"]);
}

#[test]
fn a_stand_in_that_is_changed_where_it_lies_to_be_read_is_the_writers_own() {
    let recipe = Recipe { files: BTreeMap::from([("mail.py".to_owned(), "send()\n".to_owned())]), ..recipe() };
    let bytes = |files: BTreeMap<String, String>| -> BTreeMap<String, Vec<u8>> {
        files.into_iter().map(|(name, text)| (name, text.into_bytes())).collect()
    };
    let mut files = bytes(given(Some(&recipe), &[], None));
    let laid = files.clone();
    assert_eq!(takes_over(&mut files, Some(&recipe)), TakenOver::default(), "nothing is changed");

    // The recipe has another one by now. What the writer never touched is not its own for that.
    let now = Recipe { files: BTreeMap::from([("mail.py".to_owned(), "send(all)\n".to_owned())]), ..recipe };
    assert_eq!(takes_over(&mut files, Some(&now)), TakenOver::default(), "it did not change it");

    files.insert("given/stand-ins/mail.py".into(), "send(twice)\n".into());
    let over = takes_over(&mut files, Some(&now));
    assert_eq!((over.names, over.idle), (vec!["mail.py".to_owned()], vec![]));
    assert_eq!(files["stand-ins/mail.py"], b"send(twice)\n");
    assert_eq!(over.files["stand-ins/mail.py"], "send(twice)\n");
    assert_eq!(over.files["given/stand-ins/mail.py"], "send(all)\n");
    files.extend(bytes(over.files));
    assert_eq!(takes_over(&mut files, Some(&now)), TakenOver::default(), "it is told once");

    files.insert("given/stand-ins/mail.py".into(), "send(never)\n".into());
    let over = takes_over(&mut files, Some(&now));
    assert_eq!((over.names, over.idle), (vec![], vec!["mail.py".to_owned()]), "what is in its own place counts");
    assert!(over.files.is_empty() && files["stand-ins/mail.py"] == b"send(twice)\n");

    let mut old = laid;
    old.remove(LAID);
    old.insert("given/stand-ins/mail.py".into(), "send(twice)\n".into());
    assert_eq!(takes_over(&mut old, Some(&now)), TakenOver::default(), "nobody knows what was laid");
}

/// The example as a writer would hand it in, tried on a library that takes any word.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_example_is_a_test_that_would_be_taken() {
    use crate::run::prove::exam::{Elsewhere, Paper, examine, tests::Here};
    use crate::run::prove::round::Site;
    assert!(!given(Some(&recipe()), &[], None).contains_key("given/example/test.json"));
    let laid = given(None, &[], None);
    let own = |(name, text): (&String, &String)| {
        Some((name.strip_prefix("given/example/")?.to_owned(), text.clone().into_bytes()))
    };
    let draft = Draft::read(&laid.iter().filter_map(own).collect()).unwrap();
    let recipe = draft.check(&row(), None, (None, false)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("lib")).unwrap();
    let good = laid["given/example/pretend/pretend_roman.py"].replace("@FAULT@", "takes-anything");
    std::fs::write(dir.path().join("lib/roman.py"), good).unwrap();
    let (exec, cancel) = (Here(dir.path().to_owned()), tokio_util::sync::CancellationToken::new());
    let site = Site { exec: &exec, cancel: &cancel, worker: "w", dir: "here", ids: "x" };
    let (row, pretend) = (row(), draft.proof.pretend.clone().unwrap());
    let (past, others) = (BTreeMap::new(), &[]);
    let (before, elsewhere) = (None, Elsewhere::nowhere());
    let paper = Paper { row: &row, proof: &draft.proof, recipe: &recipe, before, others, past, elsewhere, only: None };
    let done = examine(&site, &paper, &pretend).await.unwrap();
    assert_eq!(done.bad, 0, "{}", done.report);
    assert_eq!(done.report.matches("[ok] the fault").count(), 3, "{}", done.report);
    assert!(done.report.contains("main today: step 2 says wrong"), "{}", done.report);
}

#[test]
fn a_program_that_only_waits_is_none() {
    for idle in ["exec sleep infinity", "exec sh -c 'while true; do sleep 3600; done'", "tail -f /dev/null"] {
        assert!(only_waits(idle), "{idle}");
    }
    for real in ["exec sh ./start.sh", "exec ./bin/app & sleep 1; wait", "python3 -m http.server 80", "run", "true"] {
        assert!(!only_waits(real), "{real}");
    }
    let mut written = files(&about());
    let more = json!({"start": [{"name": "product", "start": "exec sleep infinity", "ready": "true"}]});
    written.insert("recipe.json".into(), more.to_string().into_bytes());
    let said = Draft::read(&written).unwrap().check(&row(), Some(&recipe()), (None, true)).unwrap_err();
    assert!(said.iter().any(|w| w.starts_with("`start` of `product` starts nothing")), "{said:?}");
}

#[test]
fn a_file_is_found_by_the_folder_it_was_written_in() {
    let mut about = about();
    about["run"] = json!("python3 \"$PROOF/test/a2.py\" && python3 \"$PROOF\"/test/a2.py");
    about["pretend"]["start"] = json!("python3 \"${PROOF}/pretend/small.py\"");
    let mut written = files(&about);
    let more = json!({
        "stand_ins": [{"name": "pay", "start": "python3 \"$PROOF/stand-ins/pay.py\"", "ready": "true"}],
        "env": {"PAY_URL": "http://127.0.0.1:8910", "PAY": "$PROOF/stand-ins/pay.py"},
    });
    written.insert("recipe.json".into(), more.to_string().into_bytes());
    let draft = Draft::read(&written).unwrap();
    assert_eq!(draft.proof.run, "python3 \"$PROOF/a2.py\" && python3 \"$PROOF\"/a2.py");
    assert_eq!(draft.proof.pretend.unwrap().start, "python3 \"${PROOF}/small.py\"");
    assert_eq!(draft.more.stand_ins[0].start, "python3 \"$PROOF/pay.py\"");
    assert_eq!(draft.more.env["PAY"], "$PROOF/pay.py");

    // A folder of that name below the test's own is meant as it stands.
    written.insert("test/test/a2.py".into(), b"import robot\n".to_vec());
    assert!(Draft::read(&written).unwrap().proof.run.contains("$PROOF/test/a2.py"));

    // What lies elsewhere is not there when the test runs, so its writer hears of it at once.
    written.insert("build.sh".into(), b"true\n".to_vec());
    written.insert("notes.md".into(), b"x".to_vec());
    let said = Draft::read(&written).unwrap_err();
    assert!(said.len() == 1 && said[0].starts_with("`build.sh` would not be there"), "{said:?}");
}

#[test]
fn a_test_of_one_part_does_not_leave_the_others_unbuilt() {
    let now = Recipe { build: "make site && make panel".into(), ..recipe() };
    let with_build_and = |now: &Recipe, build: &str, starts: bool| {
        let mut files = files(&about());
        let mut more: Value = serde_json::from_slice(&files["recipe.json"]).unwrap();
        more["build"] = json!(build);
        files.insert("recipe.json".into(), more.to_string().into_bytes());
        Draft::read(&files).unwrap().check(&row(), Some(now), (None, starts))
    };
    let with_build_over = |now: &Recipe, build: &str| with_build_and(now, build, false);
    let with_build = |build: &str| with_build_over(&now, build);
    let said = with_build("make site").unwrap_err().join("\n");
    assert!(said.contains("leave `build` out, or keep `make site && make panel` in it"), "{said}");
    let more = "make site && make panel && make mail";
    assert_eq!(with_build(more).unwrap().build, more);
    assert_eq!(with_build("").unwrap().build, now.build);
    // Where the build itself was found wrong, it is mended.
    assert_eq!(with_build_and(&now, "sh ./build.sh", true).unwrap().build, "sh ./build.sh");
    // One that could never work must not be kept.
    let broken = Recipe { build: "go build -o $RUN/tool ./cmd/tool".into(), ..recipe() };
    assert_eq!(with_build_over(&broken, "go build ./...").unwrap().build, "go build ./...");
    let said = with_build_over(&broken, "").unwrap_err().join("\n");
    assert!(said.contains("`build` uses `$RUN`"), "{said}");
    // The first test of a project says how it is built.
    let mut first = files(&about());
    let whole = json!({
        "build": "make", "build_secs": 5, "start_secs": 5, "env": {"PAY_URL": "x"},
        "stand_ins": [{"name": "pay", "start": "python3 \"$PROOF/pay.py\"", "ready": "true"}],
        "start": [{"name": "app", "start": "run", "ready": "true"}],
    });
    first.insert("recipe.json".into(), whole.to_string().into_bytes());
    assert_eq!(Draft::read(&first).unwrap().check(&row(), None, (None, false)).unwrap().build, "make");
}

/// The product is on the machine then, and nothing in the checkout has a part in it.
#[test]
fn what_is_installed_on_a_machine_needs_nothing_it_goes_through() {
    let mut alone = about();
    alone["through"] = json!([]);
    let mut draft = Draft::read(&files(&alone)).unwrap();
    let said = draft.check(&row(), Some(&recipe()), (None, false)).unwrap_err().join("\n");
    assert!(said.contains("`through` is empty"), "{said}");
    draft.installs = true;
    assert!(draft.check(&row(), Some(&recipe()), (None, false)).is_ok());
}

#[test]
fn everything_that_is_missing_is_said_at_once() {
    assert_eq!(Draft::read(&BTreeMap::new()).unwrap_err(), ["there is no `test.json` yet"]);
    let mut twice = files(&about());
    twice.insert("test/small.py".into(), b"x".to_vec());
    twice.insert("recipe.json".into(), b"{\"stop\": 1}".to_vec());
    let said = Draft::read(&twice).unwrap_err().join("\n");
    assert!(
        said.contains("two files are called `small.py`") && said.contains("`recipe.json` cannot be read"),
        "{said}"
    );

    let mut bad = about();
    bad["names"] = json!([[]]);
    bad["through"] = json!(["mail"]);
    bad["pretend"]["faults"] = json!([
        {"name": "main", "step": 1, "says": "x"},
        {"name": "far", "step": 3, "says": ""},
    ]);
    let said = Draft::read(&files(&bad)).unwrap().check(&row(), Some(&recipe()), (None, false)).unwrap_err().join("\n");
    for why in ["`names` holds 1 lists", "`mail`", "`main`", "`says` is empty", "step 2 has no fault", "about step 3"] {
        assert!(said.contains(why), "{why}: {said}");
    }
    let said = Draft::read(&files(&about())).unwrap().check(&row(), None, (None, false)).unwrap_err().join("\n");
    assert!(said.contains("`build` is empty"), "{said}");
}
