use super::*;
use crate::run::gate::{ExecCall, GateError, GateExec};
use crate::run::prove::round::Site;
use andaime_store::ProofResult;
use async_trait::async_trait;
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

const STAND_IN: &str = "stand-in.txt";

/// A recipe with a stand-in's file, and a test whose only step needs that file as it is.
fn paper(says: &str) -> (Recipe, Proof) {
    let long = |text: &str| format!("# {}\n{text}\n", says.repeat(SMALL));
    let recipe = Recipe { files: [(STAND_IN.to_owned(), "x".repeat(SMALL))].into(), ..Recipe::default() };
    let test = format!("[ \"$(wc -c < \"$PROOF/{STAND_IN}\" | tr -d ' ')\" = {SMALL} ] && echo STEP 1 ok");
    let files = [("t/a.sh".to_owned(), long(&test)), ("small".to_owned(), "s".to_owned())].into();
    (recipe, Proof { run: "sh \"$PROOF/t/a.sh\"".into(), files, secs: 20, ..Proof::default() })
}

fn site<'a>(exec: &'a dyn GateExec, cancel: &'a CancellationToken) -> Site<'a> {
    Site { exec, cancel, worker: "w", dir: "here", ids: "x" }
}

/// A worker that keeps what a command brings, and answers a call it knows as it did before.
#[derive(Default)]
struct Keeps {
    no_sandbox: bool,
    forgets: bool,
    has: Mutex<BTreeSet<String>>,
    journal: Mutex<Vec<(String, String, ToolOutput)>>,
}

impl Keeps {
    fn ids(&self) -> Vec<String> {
        self.journal.lock().unwrap().iter().map(|(id, ..)| id.clone()).collect()
    }
}

#[async_trait]
impl GateExec for Keeps {
    fn workers(&self) -> Vec<String> {
        vec!["w".into()]
    }

    fn sandboxed(&self, _worker: &str, _dir: &str) -> bool {
        !self.no_sandbox
    }

    async fn exec(&self, call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        let command = call.input["command"].as_str().unwrap().to_owned();
        let mut journal = self.journal.lock().unwrap();
        if let Some((_, before, answer)) = journal.iter().find(|(id, ..)| *id == call.id) {
            assert_eq!(*before, command, "{} names one command", call.id);
            return Ok(answer.clone());
        }
        let hashes = |verb: &str| -> BTreeSet<String> {
            let named = command.lines().filter_map(|line| line.strip_prefix(verb)?.split(' ').nth(1));
            named.map(str::to_owned).collect()
        };
        let mut has = self.has.lock().unwrap();
        if !self.forgets {
            has.extend(hashes("laid "));
        }
        let lacks: Vec<String> = hashes("kept ").difference(&has).cloned().collect();
        let mark = crate::run::repo::fingerprint("here");
        let answer = if lacks.is_empty() && !self.forgets {
            format!("@@{mark} begin\n@@{mark} steps 0\nSTEP 1 ok\n@@{mark} end\n")
        } else {
            format!("@@{mark} lacks {}\n", lacks.join(" "))
        };
        let answer = ToolOutput::ok(answer);
        journal.push((call.id, command, answer.clone()));
        Ok(answer)
    }
}

#[tokio::test]
async fn a_controller_that_starts_again_finds_the_answers_of_its_own_tries() {
    let (exec, cancel, (recipe, proof)) = (Keeps::default(), CancellationToken::new(), paper("a"));
    for _start in 0..2 {
        let site = site(&exec, &cancel);
        for turn in 1..=2 {
            let seen = site.prove(&recipe, ("A", &proof, 1), turn).await.unwrap();
            assert_eq!(seen.result, ProofResult::Green);
        }
        assert_eq!(exec.ids(), ["x.A.1.kept", "x.A.1.laid", "x.A.2.kept"]);
    }
}

#[tokio::test]
async fn files_that_do_not_stay_are_laid_once_more_and_say_nothing_about_the_product() {
    let exec = Keeps { forgets: true, ..Keeps::default() };
    let (cancel, (recipe, proof)) = (CancellationToken::new(), paper("a"));
    let tried = site(&exec, &cancel).prove(&recipe, ("A", &proof, 1), 2).await;
    assert!(matches!(tried, Err(GateError::Worker(_))), "{tried:?}");
    assert_eq!(exec.ids(), ["x.A.2.kept", "x.A.2.laid"]);
}

#[tokio::test]
async fn a_worker_without_a_sandbox_keeps_no_test() {
    let exec = Keeps { no_sandbox: true, ..Keeps::default() };
    let (cancel, (recipe, proof)) = (CancellationToken::new(), paper("a"));
    site(&exec, &cancel).prove(&recipe, ("A", &proof, 1), 2).await.unwrap();
    let journal = exec.journal.lock().unwrap();
    let (id, command, _) = &journal[0];
    assert_eq!((journal.len(), id.as_str()), (1, "x.A.2"));
    assert!(!command.contains(".andaime-files") && command.contains(&pack(ROBOT_TEXT)), "{command}");
}

/// Seen live: a stand-in got another address for `ready`, and 21 tests that brought an older copy of it could not
/// start for three hours.
#[tokio::test]
async fn a_test_with_its_own_copy_of_a_stand_in_gets_the_one_that_all_share() {
    let exec = Keeps { no_sandbox: true, ..Keeps::default() };
    let (cancel, (recipe, mut proof)) = (CancellationToken::new(), paper("a"));
    proof.files.insert(STAND_IN.into(), "older".into());
    site(&exec, &cancel).prove(&recipe, ("A", &proof, 1), 2).await.unwrap();
    let command = exec.journal.lock().unwrap()[0].1.clone();
    let brings = |text: &str| command.contains(&pack(text));
    assert!(brings(&recipe.files[STAND_IN]) && brings("s") && !brings("older"), "{command}");
}

/// A sandbox with a real shell. Its folder for passing files is another one once it is made anew.
#[cfg(target_os = "linux")]
struct Shell {
    checkout: tempfile::TempDir,
    tmp: Mutex<tempfile::TempDir>,
    calls: Mutex<Vec<(String, String)>>,
}

#[cfg(target_os = "linux")]
#[async_trait]
impl GateExec for Shell {
    fn workers(&self) -> Vec<String> {
        vec!["w".into()]
    }

    fn sandboxed(&self, _worker: &str, _dir: &str) -> bool {
        true
    }

    async fn exec(&self, call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        let command = call.input["command"].as_str().unwrap().to_owned();
        let tmp = self.tmp.lock().unwrap().path().to_owned();
        let mut shell = tokio::process::Command::new("sh");
        let done = shell.arg("-c").arg(&command).env("TMPDIR", tmp).current_dir(self.checkout.path()).output().await;
        self.calls.lock().unwrap().push((call.id, command));
        let done = done.unwrap();
        Ok(ToolOutput::ok(String::from_utf8_lossy(&[done.stdout, done.stderr].concat())))
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_file_travels_once_and_again_when_it_changed_or_the_sandbox_is_new() {
    let temp = || tempfile::tempdir().unwrap();
    let shell = Shell { checkout: temp(), tmp: Mutex::new(temp()), calls: Mutex::default() };
    let (cancel, (recipe, proof)) = (CancellationToken::new(), paper("a"));
    let site = site(&shell, &cancel);
    let (stand_in, test) = (pack(&recipe.files[STAND_IN]), |proof: &Proof| pack(&proof.files["t/a.sh"]));
    // What was asked since the last time: the end of each id, and whether the robot, the stand-in and the test
    // `proof` travelled with it.
    let asked = |proof: &Proof| -> Vec<(String, [bool; 3])> {
        let calls = std::mem::take(&mut *shell.calls.lock().unwrap());
        let with =
            |command: &str| [pack(ROBOT_TEXT), stand_in.clone(), test(proof)].map(|text| command.contains(&text));
        calls.into_iter().map(|(id, command)| (id.replace("x.A.", ""), with(&command))).collect()
    };
    let one = |id: &str, with: [bool; 3]| (id.to_owned(), with);
    let green = |seen: Result<super::super::script::Seen, GateError>| {
        let seen = seen.unwrap();
        assert_eq!((seen.result, seen.green), (ProofResult::Green, 1), "{seen:?}");
    };
    let kept = || shell.tmp.lock().unwrap().path().join(".andaime-files");

    green(site.prove_first(&recipe, ("A", &proof, 1)).await);
    assert_eq!(asked(&proof), [one("1.kept", [true; 3])]);
    green(site.prove(&recipe, ("A", &proof, 1), 2).await);
    let short = shell.calls.lock().unwrap()[0].1.len();
    assert!(short < pack(ROBOT_TEXT).len() / 2, "{short} bytes");
    assert_eq!(asked(&proof), [one("2.kept", [false; 3])]);

    let changed = paper("b").1;
    green(site.prove(&recipe, ("A", &changed, 1), 3).await);
    assert_eq!(asked(&changed), [one("3.kept", [false; 3]), one("3.laid", [false, false, true])]);

    // The product under test wrote into what is kept, or put something else in its place.
    for (turn, spoil) in [(4, "echo more >>"), (6, "f() { rm \"$1\"; mkdir \"$1\"; }; f")] {
        for file in std::fs::read_dir(kept()).unwrap() {
            let file = file.unwrap().path();
            let done = std::process::Command::new("sh").arg("-c").arg(format!("{spoil} '{}'", file.display())).status();
            assert!(done.unwrap().success());
        }
        green(site.prove(&recipe, ("A", &proof, 1), turn).await);
        let (first, again) = (format!("{turn}.kept"), format!("{turn}.laid"));
        assert_eq!(asked(&proof), [one(&first, [false; 3]), one(&again, [true; 3])]);
        green(site.prove(&recipe, ("A", &proof, 1), turn + 1).await);
        assert_eq!(asked(&proof).len(), 1, "they are kept again");
    }

    *shell.tmp.lock().unwrap() = temp();
    green(site.prove(&recipe, ("A", &proof, 1), 8).await);
    assert_eq!(asked(&proof), [one("8.kept", [false; 3]), one("8.laid", [true; 3])]);
    let left = |dir: &std::path::Path| std::fs::read_dir(dir).unwrap().count();
    assert_eq!((left(shell.checkout.path()), left(shell.tmp.lock().unwrap().path())), (0, 1), "nothing else is left");
}
