use super::super::Service;
use super::*;
use crate::run::gate::{ExecCall, GateExec};
use andaime_core::ToolOutput;
use andaime_store::{OutcomeData, OutcomeState, OutcomeStep};
use async_trait::async_trait;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

/// A worker that is this machine.
pub(in crate::run::prove) struct Here(pub PathBuf);

#[async_trait]
impl GateExec for Here {
    fn workers(&self) -> Vec<String> {
        vec!["w".into()]
    }

    async fn exec(&self, call: ExecCall, _cancel: &CancellationToken) -> Result<andaime_core::ToolOutput, GateError> {
        let command = call.input["command"].as_str().unwrap();
        let done = tokio::process::Command::new("bash").arg("-c").arg(command).current_dir(&self.0).output().await;
        let done = done.map_err(|e| GateError::Worker(e.to_string()))?;
        let text = [done.stdout, done.stderr].concat();
        Ok(ToolOutput::ok(String::from_utf8_lossy(&text)))
    }
}

pub(in crate::run::prove) fn row() -> OutcomeRow {
    let says = ["the front page leads to a form", "the note is shown", "it is there", "the post office has it once"];
    let steps = says.map(|says| OutcomeStep { says: says.into(), ..OutcomeStep::default() });
    OutcomeRow {
        project: "p".into(),
        id: "B1".into(),
        rank: 1,
        state: OutcomeState::Active,
        why: String::new(),
        data: OutcomeData { says: "They leave a note".into(), steps: steps.into(), ..OutcomeData::default() },
        best: 0,
        approach: 1,
        mark_at: 0,
        updated_at: 0,
    }
}

fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

const READY: &str = "python3 -c \"import urllib.request as u; u.urlopen('$SITE_URL/')\"";

/// A board that keeps its notes and tells the post office, its proof, and four broken ones.
pub(in crate::run::prove) fn board() -> (Recipe, Proof, Pretend) {
    let file = |name: &str, text: &str| [(name.to_owned(), text.to_owned())].into();
    let env = |name: &str, value: String| (name.to_owned(), value);
    let recipe = Recipe {
        build: "test -f board.py".into(),
        build_secs: 10,
        stand_ins: vec![Service {
            name: "post".into(),
            start: "exec python3 \"$PROOF/post.py\"".into(),
            ready: READY.replace("SITE", "POST"),
        }],
        // The product as it is on main: the same board, which forgets every note.
        start: vec![Service {
            name: "site".into(),
            start: "FAULT=forgets exec python3 board.py".into(),
            ready: READY.into(),
        }],
        start_secs: 15,
        env: [
            env("SITE_URL", format!("http://127.0.0.1:{}", port())),
            env("POST_URL", format!("http://127.0.0.1:{}", port())),
            env("POST_KEY", "k-$SEED".into()),
        ]
        .into(),
        files: file("post.py", include_str!("testdata/post.py")),
        ..Recipe::default()
    };
    let fault = |name: &str, step| Fault { name: name.into(), step, says: format!("it is {name}") };
    let pretend = Pretend {
        files: file("board.py", include_str!("testdata/board.py")),
        env: [].into(),
        start: "exec python3 \"$PROOF/board.py\"".into(),
        ready: READY.into(),
        faults: vec![fault("no-way-in", 1), fault("always-the-same", 2), fault("forgets", 3), fault("tells-twice", 4)],
    };
    let proof = Proof {
        run: "python3 \"$PROOF/board_test.py\"".into(),
        files: file("board_test.py", include_str!("testdata/board_test.py")),
        secs: 60,
        env: std::collections::BTreeMap::new(),
        through: vec!["site".into(), "post".into()],
        pretend: Some(pretend.clone()),
    };
    recipe.check().unwrap();
    proof.check(Some(&recipe)).unwrap();
    (recipe, proof, pretend)
}

async fn exam(recipe: &Recipe, proof: &Proof, pretend: &Pretend, only: Option<&str>) -> Exam {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("board.py"), include_str!("testdata/board.py")).unwrap();
    let (exec, cancel, row) = (Here(dir.path().to_owned()), CancellationToken::new(), row());
    let site = Site { exec: &exec, cancel: &cancel, worker: "w", dir: "here", ids: "x" };
    let past = BTreeMap::new();
    let paper =
        Paper { row: &row, proof, recipe, before: None, others: &[], past, elsewhere: Elsewhere::nowhere(), only };
    examine(&site, &paper, pretend).await.unwrap()
}

#[tokio::test]
async fn a_package_that_only_the_test_needs_is_declared_beside_the_products_own() {
    let (recipe, proof, _) = board();
    let recipe = Recipe { packages: vec!["jq".into(), "python3-paramiko".into()], ..recipe };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("board.py"), include_str!("testdata/board.py")).unwrap();
    std::fs::write(dir.path().join("Aptfile"), "# for the scripts\njq").unwrap();
    let (exec, cancel) = (Here(dir.path().to_owned()), CancellationToken::new());
    let site = Site { exec: &exec, cancel: &cancel, worker: "w", dir: "here", ids: "x" };
    assert_eq!(site.build(&recipe).await.unwrap(), None);
    site.prove(&recipe, ("B1", &proof, 4), 1).await.unwrap();
    let declared = std::fs::read_to_string(dir.path().join("Aptfile")).unwrap();
    assert_eq!(declared, "# for the scripts\njq\npython3-paramiko\n");
}

#[tokio::test]
async fn a_good_proof_notices_every_fault_and_says_how_main_stands() {
    let (recipe, proof, pretend) = board();
    let done = exam(&recipe, &proof, &pretend, None).await;
    assert_eq!(done.bad, 0, "{}", done.report);
    assert_eq!(done.report.lines().count(), 8, "{}", done.report);
    for part in [
        "[ok] the good pretend product: every step works",
        "[ok] the fault `no-way-in` (it is no-way-in): step 1 says stuck: Looked on / for a link like 'leave a note'",
        "[ok] the fault `forgets` (it is forgets): step 3 says wrong",
        "[ok] the fault `tells-twice` (it is tells-twice): step 4 says wrong: The post office got the note 2 times",
        "[ok] the good pretend product with `post` switched off: step 2 says wrong: Sending the form 'Leave it'",
        "[ok] the product as it is on main today: step 3 says wrong: After a restart",
    ] {
        assert!(done.report.contains(part), "{part}\n---\n{}", done.report);
    }
    let one = exam(&recipe, &proof, &pretend, Some("forgets")).await;
    assert_eq!((one.bad, one.report.lines().count()), (0, 1), "{}", one.report);
}

#[tokio::test]
async fn a_proof_that_believes_too_much_or_main_that_only_pretends_is_found_out() {
    let (mut recipe, mut proof, pretend) = board();
    // It never asks the post office, and takes any page for the right one.
    let lax = include_str!("testdata/board_test.py")
        .replace("if letters.count({\"text\": text}) != 1:", "if False:")
        .replace("if not page.shows(text):", "if False:");
    proof.files.insert("board_test.py".into(), lax.clone());
    let done = exam(&recipe, &proof, &pretend, None).await;
    assert_eq!(done.bad, 2, "{}", done.report);
    for part in ["[NOT RIGHT] the fault `always-the-same`", "[NOT RIGHT] the fault `tells-twice`"] {
        assert!(done.report.contains(part), "{part}\n---\n{}", done.report);
    }
    assert!(!done.report.contains("on main"), "main is not tried before the rest is right: {}", done.report);

    // On main another program answers for the one that should: switched off, nobody notices.
    let post = Service { name: "helper".into(), start: "exec sleep 60".into(), ready: "true".into() };
    recipe.start.push(post);
    recipe.start[0].start = "exec python3 board.py".into();
    proof.files.insert("board_test.py".into(), include_str!("testdata/board_test.py").into());
    proof.through = vec!["helper".into()];
    let done = exam(&recipe, &proof, &pretend, Some(MAIN)).await;
    assert_eq!(done.bad, 1, "{}", done.report);
    assert!(done.report.contains("[ok] the product as it is on main today: every step works"), "{}", done.report);
    assert!(done.report.contains("[NOT RIGHT] the product as it is on main with `helper` switched off"));
}

/// A command-line tool: nothing is started and nobody opens a page.
#[tokio::test]
async fn a_program_that_is_only_run_is_tried_the_same_way() {
    let test = "import os, subprocess\nfrom robot import Wrong, number, run\n\
                a, b = number('a', 2, 99), number('b', 100, 999)\n\
                def adds():\n    \
                    said = subprocess.run([os.environ['TOOL'], str(a), str(b)], capture_output=True, text=True).stdout\n    \
                    if said.strip() != str(a + b):\n        raise Wrong(f'It printed {said.strip()!r}.')\n\
                def refuses():\n    \
                    if subprocess.run([os.environ['TOOL'], 'x'], capture_output=True).returncode == 0:\n        \
                        raise Wrong('It took a word for a number.')\n\
                run(adds, refuses)\n";
    let tool = "#!/bin/sh\nF=@FAULT@\ncase \"$*\" in *[!0-9\\ ]*) [ \"$F\" = takes-words ]; exit;; esac\n\
                [ \"$F\" = fixed ] && echo 104 || echo $(($1 + $2))\n";
    let recipe = Recipe {
        build: "mkdir -p out && printf '#!/bin/sh\\necho hello\\n' > out/tool && chmod +x out/tool".into(),
        build_secs: 10,
        start_secs: 5,
        env: [("TOOL".to_owned(), "$PWD/out/tool".to_owned())].into(),
        ..Recipe::default()
    };
    let pretend = Pretend {
        files: [("tool.sh".to_owned(), tool.to_owned())].into(),
        env: [("TOOL".to_owned(), "$RUN/tool".to_owned())].into(),
        start: "sed \"s/@FAULT@/$FAULT/\" \"$PROOF/tool.sh\" > \"$TOOL\" && chmod +x \"$TOOL\"".into(),
        ready: "test -x \"$TOOL\"".into(),
        faults: vec![
            Fault { name: "fixed".into(), step: 1, says: "it always says the same".into() },
            Fault { name: "takes-words".into(), step: 2, says: "it takes words".into() },
        ],
    };
    let proof = Proof {
        run: "python3 \"$PROOF/add_test.py\"".into(),
        files: [("add_test.py".to_owned(), test.to_owned())].into(),
        secs: 20,
        pretend: Some(pretend.clone()),
        ..Proof::default()
    };
    recipe.check().unwrap();
    proof.check(Some(&recipe)).unwrap();
    let mut two = row();
    two.data.steps.truncate(2);
    let dir = tempfile::tempdir().unwrap();
    let (exec, cancel) = (Here(dir.path().to_owned()), CancellationToken::new());
    let site = Site { exec: &exec, cancel: &cancel, worker: "w", dir: "here", ids: "x" };
    let paper = Paper {
        row: &two,
        proof: &proof,
        recipe: &recipe,
        before: None,
        others: &[],
        past: BTreeMap::new(),
        elsewhere: Elsewhere::nowhere(),
        only: None,
    };
    let done = examine(&site, &paper, &pretend).await.unwrap();
    assert_eq!(done.bad, 0, "{}", done.report);
    assert!(
        done.report.contains("[ok] the fault `fixed` (it always says the same): step 1 says wrong"),
        "{}",
        done.report
    );
    assert!(done.report.contains("main today: step 1 says wrong: It printed 'hello'."), "{}", done.report);
}

/// Seen live: who mended one test changed the staff's name and password for all of them, and two other
/// outcomes that worked in part fell back to nothing. Nobody had tried those.
#[tokio::test]
async fn what_works_in_part_must_go_on_working_when_the_recipe_changes() {
    let test = |lines: &str| Proof {
        run: "python3 \"$PROOF/a.py\"".into(),
        files: [("a.py".to_owned(), format!("import os\nfrom robot import Wrong, run\n{lines}"))].into(),
        secs: 20,
        ..Proof::default()
    };
    let name = "def name():\n    if os.environ['STAFF'] != 'ana':\n        raise Wrong('No such staff.')\n";
    let never = "def never():\n    raise Wrong('It is not built.')\n";
    let (named, unbuilt) = (format!("{name}{never}run(name, never)\n"), format!("{never}run(never, never)\n"));
    let recipe = |staff: &str| Recipe {
        build: "true".into(),
        build_secs: 10,
        start_secs: 5,
        env: [("STAFF".to_owned(), staff.to_owned())].into(),
        ..Recipe::default()
    };
    let mut two = row();
    two.data.steps.truncate(2);
    let other = |id: &str, lines: &str, green: u32| Other {
        row: OutcomeRow { id: id.into(), ..two.clone() },
        proof: test(lines),
        green,
        ms: 0,
    };
    let others = [other("A6", &named, 1), other("A7", &unbuilt, 1)];
    let (before, same, new) = (recipe("ana"), recipe("ana"), recipe("bob"));
    let own = test(&format!("{never}run(never, never)\n"));
    for (recipe, bad) in [(&same, 0), (&new, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let (exec, cancel) = (Here(dir.path().to_owned()), CancellationToken::new());
        let site = Site { exec: &exec, cancel: &cancel, worker: "w", dir: "here", ids: "x" };
        let mut paper = Paper {
            row: &two,
            proof: &own,
            recipe,
            before: Some(&before),
            others: &others,
            past: BTreeMap::new(),
            elsewhere: Elsewhere::nowhere(),
            only: Some(MAIN),
        };
        let done = examine(&site, &paper, &Pretend::default()).await.unwrap();
        assert_eq!(done.bad, bad, "{}", done.report);
        let fell = "[NOT RIGHT] A6 (\"They leave a note\"), which works today up to step 1, with your changes to \
                    the recipe: step 1 says wrong: No such staff. Without them it goes further";
        assert_eq!(done.report.contains(fell), bad == 1, "{}", done.report);
        assert!(done.report.contains("[ok] A7") && done.report.contains("It is the same without them"));

        // The next exam asks only what did not go on with this recipe.
        paper.past = done.past;
        let next = examine(&site, &paper, &Pretend::default()).await.unwrap();
        let known = if bad == 0 { "[ok] A6, A7: tried with this same recipe" } else { "[ok] A7: tried with this" };
        assert!(next.report.contains(known), "{}", next.report);
        assert_eq!((next.bad, next.report.contains(fell)), (bad, bad == 1), "{}", next.report);
    }
}

/// One program of the product stops and comes back, and the pretend product plays that.
#[tokio::test]
async fn one_program_is_switched_off_and_on_in_the_real_product_and_the_pretend_one() {
    let test = "import os\nfrom robot import run, switch_off, switch_on, wait_until\n\
                def says(word):\n    \
                    path = os.path.join(os.environ['RUN'], 'status')\n    \
                    wait_until(lambda: open(path).read().strip() == word, 3, f'The status does not say {word}.')\n\
                def well():\n    says('fine')\n\
                def down():\n    switch_off('back')\n    says('down')\n\
                def again():\n    switch_on('back')\n    says('fine')\n\
                run(well, down, again)\n";
    let watch = |fine: &str| {
        format!("while :; do if {fine}; then w=fine; else w=down; fi; echo $w > \"$RUN/status\"; sleep 0.1; done")
    };
    let service = |name: &str, start: String, ready: &str| Service { name: name.into(), start, ready: ready.into() };
    let back = "trap 'rm -f \"$RUN/up\"; exit 0' TERM; touch \"$RUN/up\"; sleep 60 & wait";
    let recipe = Recipe {
        build: "true".into(),
        build_secs: 10,
        start_secs: 5,
        start: vec![
            service("back", back.into(), "test -e \"$RUN/up\""),
            service("front", watch("[ -e \"$RUN/up\" ]"), "test -s \"$RUN/status\""),
        ],
        ..Recipe::default()
    };
    let good = "{ [ ! -e \"$RUN/off/back\" ] || [ \"$FAULT\" = always-fine ]; } && [ \"$FAULT\" != never-fine ] \
                && { [ \"$FAULT\" != stays-down ] || [ ! -d \"$RUN/off\" ]; }";
    let fault = |name: &str, step| Fault { name: name.into(), step, says: "it does not see it".into() };
    let pretend = Pretend {
        start: watch(good),
        ready: "test -s \"$RUN/status\"".into(),
        faults: vec![fault("never-fine", 1), fault("always-fine", 2), fault("stays-down", 3)],
        ..Pretend::default()
    };
    let proof = Proof {
        run: "python3 \"$PROOF/status_test.py\"".into(),
        files: [("status_test.py".to_owned(), test.to_owned())].into(),
        secs: 30,
        pretend: Some(pretend.clone()),
        ..Proof::default()
    };
    recipe.check().unwrap();
    proof.check(Some(&recipe)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (exec, cancel) = (Here(dir.path().to_owned()), CancellationToken::new());
    let site = Site { exec: &exec, cancel: &cancel, worker: "w", dir: "here", ids: "x" };
    let mut three = row();
    three.data.steps.truncate(3);
    let paper = Paper {
        row: &three,
        proof: &proof,
        recipe: &recipe,
        before: None,
        others: &[],
        past: BTreeMap::new(),
        elsewhere: Elsewhere::nowhere(),
        only: None,
    };
    let done = examine(&site, &paper, &pretend).await.unwrap();
    assert_eq!(done.bad, 0, "{}", done.report);
    assert!(done.report.contains("main today: every step works"), "{}", done.report);

    let with = |name: &str, body: &str| Proof {
        run: format!("python3 \"$PROOF/{name}\""),
        files: [(name.to_owned(), body.to_owned())].into(),
        ..proof.clone()
    };
    let wrong_name = with("name_test.py", "import robot\nrobot.run(lambda: robot.switch_off('backend'))\n");
    let seen = site.prove(&recipe, ("A", &wrong_name, 3), 1).await.unwrap();
    assert_eq!(seen.result, ProofResult::Broken, "{seen:?}");
    assert!(seen.detail.contains("no program or stand-in `backend`, only: front back"), "{seen:?}");
    // As `pkill -f` does it: the name is in the command line of the shell that runs the test too.
    let own = with(
        "ends_itself.py",
        "import os\nme, all = os.getpid(), [int(p) for p in os.listdir('/proc') if p.isdigit()]\n\
         for p in [p for p in all if p != me]:\n    \
             try:\n        \
                 if b'ends_itself.py' in open(f'/proc/{p}/cmdline', 'rb').read():\n            os.kill(p, 9)\n    \
             except OSError:\n        pass\n",
    );
    let nothing_started = Recipe { start: Vec::new(), ..recipe.clone() };
    let seen = site.prove(&nothing_started, ("A", &own, 3), 2).await.unwrap();
    assert_eq!(seen.result, ProofResult::Broken, "{seen:?}");
    assert!(seen.detail.contains("robot.switch_off"), "{seen:?}");
}

#[tokio::test]
async fn the_robot_customer_does_what_it_says() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("robot.py"), super::super::ROBOT_TEXT).unwrap();
    std::fs::write(dir.path().join("sitecustomize.py"), super::super::HEARS_TEXT).unwrap();
    for (name, test) in [
        ("robot_heard_test.py", include_str!("testdata/robot_heard_test.py")),
        ("robot_measure_test.py", include_str!("testdata/robot_measure_test.py")),
        ("robot_test.py", include_str!("testdata/robot_test.py")),
        ("robot_upload_test.py", include_str!("testdata/robot_upload_test.py")),
    ] {
        std::fs::write(dir.path().join(name), test).unwrap();
        let ran = tokio::process::Command::new("python3").arg(name).current_dir(dir.path()).output().await.unwrap();
        assert!(ran.status.success(), "{name}: {}", String::from_utf8_lossy(&ran.stderr));
    }
}

/// Whoever runs those tests by hand tries the same file.
#[tokio::test]
async fn joined_by_hand_the_robot_customer_is_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/src/run/prove/testdata/join_robot.py");
    let ran = tokio::process::Command::new("python3").arg(script).arg(dir.path()).output().await.unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(std::fs::read_to_string(dir.path().join("robot.py")).unwrap(), super::super::ROBOT_TEXT);
}
