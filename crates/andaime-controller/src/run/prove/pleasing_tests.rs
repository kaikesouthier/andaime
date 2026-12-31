//! A product that does something only for its test is seen by its own words.

use super::*;
use crate::run::prove::loop_tests::Loop;

#[test]
fn a_line_that_speaks_of_what_tries_the_product_is_told_from_one_that_does_not() {
    for speaks in [
        "# Write $RUN/exit_code so the prove harness can read it",
        "// The test expects lines in this order.",
        "PANEL_IP = env(\"PANEL_IP\")  # set by the test harness",
        "/* kept hidden, for the tests */",
    ] {
        assert!(speaks_of_tests(speaks), "{speaks}");
    }
    for fine in [
        "harnessed = True",
        "Send a test e-mail",
        "for the testimonials",
        "\"Your free test ends today\"",
        "# so the newest comes first",
    ] {
        assert!(!speaks_of_tests(fine), "{fine}");
    }
}

#[test]
fn the_auditor_of_a_change_is_asked_what_is_only_there_for_a_test() {
    let adds = |path: &str, lines: &str| format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1,2 @@\n{lines}\n");
    let asked = of_the_change(&adds("src/run.py", "+    note(pid)  # the harness reads `game.pid`")).unwrap();
    assert!(asked.contains("- `src/run.py`: `note(pid)  # the harness reads 'game.pid'`"), "{asked}");
    for fine in [
        adds("tests/harness.py", "+# the harness starts it"),
        adds("docs/testing.md", "+The harness starts it."),
        adds("stand-ins/game.py", "+# for the test: ends with 3"),
        adds("src/run.py", "-# for the test"),
        adds("src/run.py", "-# for the test\n+    # for the test"),
        adds("src/run.py", "+note(pid)"),
    ] {
        assert_eq!(of_the_change(&fine), None, "{fine}");
    }
}

#[tokio::test]
async fn who_brings_it_is_asked_once_and_not_for_what_was_there() {
    let l = Loop::new(&["A"]).await;
    let ctx = &l.kit.ctx;
    let main = || l.git.rev("main").unwrap();
    let old = "# the harness starts it\nrun()\n";
    l.git.commit_all_on(&main(), "main", &[("game.py", old)]);
    let new = format!("{old}# so the test finds it\nnote(pid)\n");
    let all = [("game.py", new.as_str()), ("tests/a_test.py", "# for the test\n")];
    l.git.commit_all_on(&main(), "side", &all);
    l.git.commit_all_on(&main(), "fine", &[("game.py", format!("{old}note()\n").as_str())]);
    let (side, fine) = (l.git.rev("side").unwrap(), l.git.rev("fine").unwrap());
    let changed: Vec<String> = all.iter().map(|(file, _)| (*file).to_owned()).collect();
    let id = l.kit.add_task("Start the game").await;
    let mut build = ctx.store.task(&id).await.unwrap().unwrap();
    build.data.outcome = Some("A".into());

    assert!(asked_once(ctx, &build, &fine, &changed).await.unwrap().is_none(), "it was there before");
    let told = asked_once(ctx, &build, &side, &changed).await.unwrap().unwrap();
    assert!(
        told.is_error && told.content.contains("\n\n- `game.py`: `# so the test finds it`\n\n"),
        "{}",
        told.content
    );
    assert!(told.content.contains("The test of A has to change"), "{}", told.content);
    assert!(asked_once(ctx, &build, &side, &changed).await.unwrap().is_none(), "it is told once");
}
