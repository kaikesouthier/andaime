use super::*;
use andaime_core::ToolOutput;
use andaime_store::ProofResult;

fn said(steps: &str, code: &str) -> ToolOutput {
    ToolOutput::ok(format!("@@m steps {code}\n{steps}\n@@m err\nboom\n@@m log backend\nlistening\n\n[exit code 0]"))
}

/// What `command` prints, run in a new folder.
#[cfg(target_os = "linux")]
pub(super) async fn ran(command: &str) -> ToolOutput {
    let dir = tempfile::tempdir().unwrap();
    let done = tokio::process::Command::new("sh").arg("-c").arg(command).current_dir(dir.path()).output().await;
    ToolOutput::ok(String::from_utf8_lossy(&done.unwrap().stdout))
}

fn read(steps: &str, code: &str) -> Seen {
    read_proof(&said(steps, code), "m", 3).unwrap()
}

#[test]
fn every_step_true_is_green_and_the_first_other_one_ends_the_run() {
    let all = read("STEP 1 ok\nSTEP 2 ok\nNOTE made ana@example.test\nSTEP 3 ok", "0");
    assert_eq!((all.result, all.green, all.notes.as_str()), (ProofResult::Green, 3, "made ana@example.test"));
    assert!(all.log.contains("--- backend ---\nlistening"), "{}", all.log);
    let two = read("STEP 1 ok\nSTEP 2 wrong the page still says Sign in\nafter the form was sent\nSTEP 3 ok", "1");
    assert_eq!((two.result, two.green), (ProofResult::Wrong, 1));
    assert_eq!(two.detail, "the page still says Sign in\nafter the form was sent");
    let keys = read("STEP 1 ok\nWENT GET /keys -> 200: {\"ssh_keys\": []}\nSTEP 2 wrong no key", "1");
    assert_eq!((keys.green, keys.detail.as_str()), (1, "no key"));
    let end = "--- what the test asked last, and what came back ---\nGET /keys -> 200: {\"ssh_keys\": []}\n";
    assert!(keys.log.contains("listening") && keys.log.ends_with(end), "{}", keys.log);
    let asked =
        "HEARD shop: GET /pack -> 200: {\"java\": 17}\nWENT POST /install -> 200\nSTEP 1 wrong no file\nHEARD late\n";
    let end = "\n--- what the product asked outside services during this step, and what they answered ---\nshop: GET /pack -> \
               200: {\"java\": 17}\n--- what the test asked last, and what came back ---\nPOST /install -> 200\n";
    assert!(read(asked, "1").log.ends_with(end), "{}", read(asked, "1").log);
    let all = read("STEP 1 ok\nSTEP 2 ok\nSTEP 3 ok\nHEARD shop: GET /dir -> 404\nHEARD bank: nothing\n", "0");
    assert!(all.asked_of("shop").contains("asked it, and this came back:\n- GET /dir -> 404\nIf that is no answer"));
    assert!(all.asked_of("bank").contains("did not ask it anything either") && all.asked_of("sho").is_empty());
    assert!(!all.log.contains("GET /dir") && read(asked, "1").heard.is_empty(), "{}", all.log);
    let stuck = read("STEP 1 stuck no button Create account", "1");
    assert_eq!((stuck.result, stuck.green), (ProofResult::CouldNotAct, 0));
    let refused = read("STEP 1 ok\nSTEP 2 refused The field takes only digits.", "1");
    assert_eq!((refused.result, refused.green), (ProofResult::Broken, 1));
    assert_eq!(refused.detail, "The field takes only digits. Type what the field asks for.");
    assert_eq!(refused.refused.as_deref(), Some("The field takes only digits."));
}

#[test]
fn whoever_tries_something_out_gets_back_all_that_was_printed() {
    let tried = read_try(&said("made ana\nSTEP 1 ok\nSTEP 2 wrong ben reads the notes of ana", "1"), "m").unwrap();
    assert!(tried.up);
    assert_eq!((tried.seen.result, tried.seen.green), (ProofResult::Wrong, 1));
    let printed = "--- your script, which ended with exit code 1 ---\nmade ana\nSTEP 1 ok\nSTEP 2 wrong ben reads the \
                       notes of ana\n--- what it wrote to stderr ---\nboom\n--- the log of `backend` ---\nlistening\n";
    assert!(tried.printed.starts_with(printed), "{}", tried.printed);

    let down = ToolOutput::ok("@@m begin\n@@m start backend\nno route to host\n@@m log backend\nbye\n@@m end\n");
    let tried = read_try(&down, "m").unwrap();
    assert!(!tried.up && tried.seen.detail.contains("no route to host"), "{tried:?}");
    assert!(read_try(&ToolOutput::error("docker is gone"), "m").is_err());
}

#[test]
fn a_proof_that_says_nothing_about_a_step_is_broken_itself() {
    for (steps, code, why) in [
        ("STEP 1 ok", "1", "exit code 1. boom"),
        ("", "124", "its time was over"),
        ("STEP 2 ok", "0", "where step 1 was next"),
        ("STEP 1 maybe", "0", "no answer to a step"),
        ("STEP 1 ok\nSTEP 2 ok\nSTEP 3 ok\nSTEP 4 ok", "0", "where step 4 was next"),
    ] {
        let seen = read(steps, code);
        assert_eq!(seen.result, ProofResult::Broken, "{steps}");
        assert!(seen.detail.contains(why), "{steps}: {}", seen.detail);
    }
    let later = read_proof(&said("STEP 1 ok\nSTEP 2 later no place was free", "1"), "m", 3);
    assert_eq!(later.unwrap_err(), "step 2 could not be tried now: no place was free");
    // What was to give the place had broken: waiting again would bring as little.
    let out = "@@m steps 1\nSTEP 1 later no place was free\n@@m aside bank\nlistening\n@@m aside harness\n\
                   listening\nTraceback (most recent call last)\nUnboundLocalError: '_taken'\n@@m end\n";
    let why = read_proof(&ToolOutput::ok(out), "m", 3).unwrap_err();
    assert!(why.starts_with("step 1 could not be tried now: no place was free\n`harness` broke meanwhile."), "{why}");
    assert!(why.ends_with("UnboundLocalError: '_taken'") && why.contains(BROKE), "{why}");
}

#[test]
fn a_product_that_does_not_build_or_start_is_red_and_a_silent_worker_is_not() {
    let down = ToolOutput::ok("@@m start backend\nit ended by itself with exit code 1\n@@m log backend\nno module\n");
    let seen = read_proof(&down, "m", 3).unwrap();
    assert_eq!((seen.result, seen.green), (ProofResult::NotStarted, 0));
    assert!(seen.detail.contains("`backend`: it ended by itself") && seen.log.contains("no module"), "{seen:?}");
    let stand_in = ToolOutput::ok("@@m stand_in proxmox\nit was not ready after 5 s\n");
    assert_eq!(read_proof(&stand_in, "m", 3).unwrap().result, ProofResult::Broken, "not the product's fault");
    assert!(read_proof(&ToolOutput::error("no space left"), "m", 3).is_err());
    let shot = ToolOutput::ok("@@m begin\n[processes the command left running in the background were killed]\n");
    let seen = read_proof(&shot, "m", 3).unwrap();
    assert_eq!(seen.result, ProofResult::Broken, "a test that kills its own shell is no silent worker");
    assert!(seen.detail.contains("pkill -f") && seen.detail.contains("switch_off"), "{}", seen.detail);

    assert_eq!(read_build(&ToolOutput::ok("@@m build 0\nfine"), "m", 9).unwrap(), None);
    let broken = read_build(&ToolOutput::ok("@@m build 2\ntype error"), "m", 9).unwrap().unwrap();
    assert_eq!((broken.result, broken.log.as_str()), (ProofResult::NotStarted, "type error"));
    let slow = ToolOutput::error("compiling the product\n").with_metadata(serde_json::json!({"timed_out": true}));
    let timed = read_build(&slow, "m", 9).unwrap().unwrap();
    assert_eq!((timed.result, timed.log.as_str()), (ProofResult::TimedOut, "compiling the product"));
    assert!(timed.detail.contains("not done after 9 s"));
    assert!(read_build(&ToolOutput::error("no space left"), "m", 9).is_err());
}

#[test]
fn a_product_that_prints_marks_or_steps_of_its_own_changes_nothing() {
    let out =
        ToolOutput::ok("@@m steps 1\nSTEP 1 wrong nothing there\n@@m log backend\nSTEP 1 ok\n@@x steps 0\nSTEP 2 ok\n");
    let seen = read_proof(&out, "m", 1).unwrap();
    assert_eq!((seen.result, seen.green), (ProofResult::Wrong, 0));
}

#[test]
fn quotes_and_the_runs_own_folders_survive_the_shell() {
    assert_eq!(word("it's"), r"'it'\''s'");
    let all = BTreeMap::from([("API".to_owned(), String::new())]);
    let setting = |value: &str| setting(value, &all);
    assert_eq!(setting("$RUN/a b.db"), "''\"$RUN\"'/a b.db'");
    assert_eq!(setting("$PWD/out/tool"), "''\"$PWD\"'/out/tool'");
    assert_eq!(setting("$HOME"), "'$HOME'", "nothing else is filled in");
    assert_eq!(setting("a's $REAL_API/v1"), "'a'\\''s '\"$REAL_API\"'/v1'", "what a setting hides");
    assert_eq!(setting("$REAL_KEY and $REAL_API_2"), "'$REAL_KEY and $REAL_API_2'");
}

/// Seen live: the start script of a game panel ended the test's mod shop and started one of its own. The test said that
/// the panel only pretends, and seven agents took the test for wrong.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn who_answers_in_place_of_a_stand_in_that_is_off_is_noticed() {
    let service = |name: &str, start: &str| Service {
        name: name.into(),
        start: format!("{start}; touch \"$RUN/{name}\"; exec sleep 60"),
        ready: format!("test -e \"$RUN/{name}\""),
    };
    let proof = Proof { run: "echo STEP 1 ok".into(), secs: 30, ..Proof::default() };
    for (start, instead) in [("true", false), ("touch \"$RUN/shop\"", true)] {
        let recipe = Recipe {
            stand_ins: vec![service("shop", "true")],
            start: vec![service("app", start)],
            start_secs: 10,
            ..Recipe::default()
        };
        for (recipe, instead) in [(recipe.without("shop"), instead), (recipe, false)] {
            let out = ran(&prove(&recipe, &proof, &Carry::default(), "m", "s")).await;
            let seen = read_proof(&out, "m", 1).unwrap();
            assert_eq!((seen.result, seen.instead), (ProofResult::Green, instead), "{start}: {}", out.content);
        }
    }
}

/// Seen live: a game panel looked for `dependency_type: "loader"`, which the shop beside it never says. Its
/// builder guessed for two hours: nobody had told them what the shop answers.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn what_a_stand_in_was_asked_is_told_when_a_step_fails() {
    let ready =
        |port: &str| format!("python3 -c \"import urllib.request as u; u.urlopen('http://127.0.0.1:{port}/up')\"");
    let shop = "import http.server as h\nclass S(h.BaseHTTPRequestHandler):\n def do_GET(s):\n  s.send_response(200); \
                s.end_headers(); s.wfile.write(b'{\"java\": 17}')\nh.HTTPServer(('127.0.0.1', 47311), S).serve_forever()\n";
    let panel = "import http.server as h, os, urllib.request as u\nclass S(h.BaseHTTPRequestHandler):\n def do_GET(s):\n  if \
                 s.path != '/up': u.urlopen('http://127.0.0.1:47311/pack').read()\n  s.send_response(200); \
                 s.end_headers(); s.wfile.write(os.environ.get('HEARD', 'none').encode())\nh.HTTPServer(('127.0.0.1', \
                 47312), S).serve_forever()\n";
    let test = "import robot\ndef step():\n said = robot.ask('GET', robot.SITE + '/install')\n raise robot.Wrong(f'no file, \
                {said}')\nrobot.run(step)\n";
    let file = |name: &str, text: &str| (name.to_owned(), text.to_owned());
    let recipe = Recipe {
        stand_ins: vec![Service {
            name: "shop".into(),
            start: "exec python3 \"$PROOF/shop.py\"".into(),
            ready: ready("47311"),
        }],
        start: vec![Service {
            name: "panel".into(),
            start: "exec python3 \"$PROOF/panel.py\"".into(),
            ready: ready("47312"),
        }],
        env: [file("SITE_URL", "http://127.0.0.1:47312")].into(),
        files: [file("shop.py", shop), file("panel.py", panel)].into(),
        start_secs: 20,
        ..Recipe::default()
    };
    let proof = Proof {
        run: "python3 \"$PROOF/a.py\"".into(),
        files: [file("a.py", test)].into(),
        secs: 30,
        ..Proof::default()
    };
    let out = ran(&prove(&recipe, &proof, &Carry { shared: true, own: true, ..Carry::default() }, "m", "s")).await;
    let seen = read_proof(&out, "m", 1).unwrap();
    assert_eq!((seen.result, seen.detail.as_str()), (ProofResult::Wrong, "no file, (200, 'none')"), "{}", out.content);
    let told = "what they answered ---\nshop: GET /pack -> 200: {\"java\": 17}\n--- what the test asked last";
    assert!(seen.log.contains(told), "{}", seen.log);
}

/// The real thing: a small product that keeps its data in a file, and one that forgets it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_product_is_started_restarted_asked_and_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let service =
        |start: &str| Service { name: "app".into(), start: start.into(), ready: "test -e \"$RUN/up\"".into() };
    // It counts its starts in the data folder, starts a program that the test brings, and removes its mark when it
    // is stopped.
    let app = "game --world one || exit 9; n=$(cat \"$RUN/n\" 2>/dev/null || echo 0); echo $((n+1)) > \"$RUN/n\"; echo started; \
                   trap 'rm -f \"$RUN/up\"; exit 0' TERM; touch \"$RUN/up\"; sleep 60 & wait";
    let recipe = Recipe {
        build: "echo built > out".into(),
        start: vec![service(app)],
        start_secs: 10,
        env: [("GREETING".to_owned(), "it's $SEED".to_owned())].into(),
        files: [("bin/game".to_owned(), "#!/bin/sh\necho \"$@\" >> \"$RUN/played\"\n".to_owned())].into(),
        ..Recipe::default()
    };
    let proof = Proof {
            run: "sh \"$PROOF/t/a.sh\"".into(),
            files: [(
                "t/a.sh".to_owned(),
                "[ \"$GREETING\" = \"it's s33d\" ] && echo STEP 1 ok\nsh \"$RESTART\" || echo STEP 2 wrong it did not come \
                 back\n[ \"$(cat \"$RUN/n\")\" = 2 ] && [ \"$(grep -cx -e '--world one' \"$RUN/played\")\" = 2 ] && echo \
                 STEP 2 ok\n"
                    .to_owned(),
            )]
            .into(),
            secs: 30,
            ..Proof::default()
        };
    let run = |command: String| {
        let dir = dir.path().to_owned();
        async move {
            let done = tokio::process::Command::new("sh").arg("-c").arg(command).current_dir(dir).output().await;
            let done = done.unwrap();
            ToolOutput::ok(format!(
                "{}{}",
                String::from_utf8_lossy(&done.stdout),
                String::from_utf8_lossy(&done.stderr)
            ))
        }
    };
    // Another test of the same product has a setting of its own, made of what the recipe's hides.
    let mut own = proof.clone();
    own.env = [("GREETING".to_owned(), "$REAL_GREETING's $SEED".to_owned())].into();
    let told = format!("GREETING=it\n{}", prove(&recipe, &own, &Carry::default(), "m", "s33d"));
    let out = run(format!("export {told}")).await;
    assert_eq!(read_proof(&out, "m", 2).unwrap().green, 2, "{}", out.content);

    assert_eq!(read_build(&run(build(&recipe, "m")).await, "m", 9).unwrap(), None);
    assert!(dir.path().join("out").exists(), "it is built in the checkout");
    let out = run(prove(&recipe, &proof, &Carry::default(), "m", "s33d")).await;
    let seen = read_proof(&out, "m", 2).unwrap();
    assert_eq!((seen.result, seen.green), (ProofResult::Green, 2), "{seen:?} {}", out.content);
    assert_eq!(seen.log.matches("started").count(), 2, "both starts are in the log: {}", seen.log);

    let dead = Recipe { start: vec![service("echo no such file; exit 3")], ..recipe.clone() };
    let seen = read_proof(&run(prove(&dead, &proof, &Carry::default(), "m", "s")).await, "m", 2).unwrap();
    assert_eq!(seen.result, ProofResult::NotStarted);
    assert!(seen.detail.contains("exit code 3") && seen.log.contains("no such file"), "{seen:?}");
    let late = Recipe { start: vec![service("sleep 60")], start_secs: 1, ..recipe };
    let seen = read_proof(&run(prove(&late, &proof, &Carry::default(), "m", "s")).await, "m", 2).unwrap();
    assert!(seen.detail.contains("not ready after 1 s: `ready` ended with exit code 1"), "{seen:?}");
}
