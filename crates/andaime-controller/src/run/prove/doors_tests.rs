//! The product keeps to what real services have, and has no door for tests.

use super::*;
use crate::run::prove::Pretend;
use crate::run::prove::loop_tests::Loop;

fn files(texts: &[&str]) -> BTreeMap<String, String> {
    texts.iter().enumerate().map(|(n, text)| (format!("{n}.py"), (*text).to_owned())).collect()
}

#[test]
fn the_addresses_of_a_text_are_found_whole_and_without_what_is_filled_in() {
    let text = "ask(f\"{SITE}/_test/age-topup\") x('/_test/pay/' + id) /_test/pay/{id} /_test/ http://h/_test/a.json?x=1 my_test/b";
    assert_eq!(addresses(text).into_iter().collect::<Vec<_>>(), ["/_test/a.json", "/_test/age-topup", "/_test/pay"]);
}

#[test]
fn a_test_that_needs_a_door_in_the_product_is_told_apart_from_one_that_asks_a_stand_in() {
    let test = "ask(SITE + '/_test/age')\nask(MAIL + '/_test/letters')\nask(PAY + '/_test/pay/' + id)";
    let pretend =
        Pretend { files: files(&["if path == '/_test/age': old()\nask(PAY + '/_test/pay')"]), ..Pretend::default() };
    let proof = Proof { files: files(&[test]), pretend: Some(pretend), ..Proof::default() };
    let recipe = Recipe { files: files(&["'/_test/pay/'", "'/_test/letters'"]), ..Recipe::default() };
    let found = of_the_product(&proof, &recipe);
    assert_eq!(found, ["/_test/age"]);
    assert!(note(&found).contains("asks for `/_test/age`") && question(&found).contains("asks for `/_test/age`"));
    let without = Proof { pretend: None, ..proof };
    assert!(of_the_product(&without, &recipe).is_empty());
    assert_eq!((note(&[]), question(&[])), (String::new(), String::new()));
}

#[test]
fn the_auditor_of_a_change_is_asked_about_the_doors_it_brings() {
    let adds = |path: &str, line: &str| {
        format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1,2 @@\n{line}\n")
    };
    let asked = of_the_change(&adds("src/web.py", "+    if path == \"/_test/clock\":")).unwrap();
    assert!(asked.contains("`/_test/clock` in `src/web.py`."), "{asked}");
    for fine in [
        adds("tests/test_web.py", "+    ask(\"/_test/clock\")"),
        adds("docs/testing.md", "+Ask `/_test/clock` of the stand-in."),
        adds("stand-ins/mail.py", "+    if path == \"/_test/letters\":"),
        adds("src/web.py", "-    if path == \"/_test/clock\":"),
        adds("src/web.py", "-if path == \"/_test/clock\":\n+    if path == \"/_test/clock\":"),
        adds("src/web.py", "+    if path == \"/clock\":"),
    ] {
        assert_eq!(of_the_change(&fine), None, "{fine}");
    }
    let many: Vec<String> = (0..9).map(|n| format!("+get(\"/_test/{n}a\")")).collect();
    assert!(of_the_change(&adds("src/web.py", &many.join("\n"))).unwrap().contains(", and 3 more."));
}

#[tokio::test]
async fn a_product_that_asks_what_only_a_stand_in_has_is_told_of_once() {
    let l = Loop::new(&["A"]).await;
    let ctx = &l.kit.ctx;
    let old = "send(url + '/_test/old')\n";
    l.git.commit_all_on(&l.git.rev("main").unwrap(), "main", &[("mail.py", old)]);
    let post = format!("import web\n{old}  send(url + '/_test/send')\n");
    let all = [
        ("mail.py", post.as_str()),
        ("shop.py", "print('no door')\n"),
        ("stand-ins/post.py", "if path == '/_test/letters': pass\n"),
        ("fake_mail.py", "'/_test/letters'\n"),
        ("tests/mail_test.py", "ask('/_test/letters')\n"),
        ("docs/mail.md", "`/_test/letters` shows them\n"),
    ];
    l.git.commit_all_on(&l.git.rev("main").unwrap(), "side", &all);
    let sha = l.git.rev("side").unwrap();
    let changed: Vec<String> = all.iter().map(|(file, _)| (*file).to_owned()).collect();
    let id = l.kit.add_task("Send the letters").await;
    let mut build = ctx.store.task(&id).await.unwrap().unwrap();
    build.data.outcome = Some("A".into());

    assert_eq!(
        doors_in(ctx, &sha, &changed).await.unwrap(),
        [("mail.py".to_owned(), "send(url + '/_test/send')".to_owned())]
    );
    assert!(doors_in(ctx, &sha, &["shop.py".to_owned()]).await.unwrap().is_empty(), "the others are not this change's");
    assert!(doors_in(ctx, "not-a-commit", &changed).await.unwrap().is_empty());

    let told = asked_once(ctx, &build, &sha, &changed).await.unwrap().unwrap();
    assert!(told.is_error && told.content.contains("- `mail.py`: `send(url + '/_test/send')`"), "{}", told.content);
    assert!(told.content.contains("The test of A has to change"), "{}", told.content);
    assert!(asked_once(ctx, &build, &sha, &changed).await.unwrap().is_none(), "it is told once");
}

/// Seen live: a panel's doors were taken out of main while somebody was at work on another part of the same file.
#[tokio::test]
async fn a_door_that_main_had_when_the_work_began_is_not_brought_by_it() {
    let l = Loop::new(&["A"]).await;
    let ctx = &l.kit.ctx;
    let door = "if path == '/_test/clock': tick()\n";
    l.git.commit_all_on(&l.git.rev("main").unwrap(), "main", &[("web.py", door)]);
    let work = format!("{door}if path == '/mine': page()\n");
    l.git.commit_all_on(&l.git.rev("main").unwrap(), "side", &[("web.py", work.as_str())]);
    let changed = ["web.py".to_owned()];
    let from = |branch: &str| l.git.rev(branch).unwrap();
    l.git.commit_all_on(&from("main"), "main", &[("web.py", "print('no door')\n")]);
    assert!(
        doors_in(ctx, &from("side"), &changed).await.unwrap().is_empty(),
        "main took it out, and so will the merge"
    );
    // Whoever begins at main as it is now and puts it back does bring it.
    l.git.commit_all_on(&from("main"), "later", &[("web.py", work.as_str())]);
    assert_eq!(doors_in(ctx, &from("later"), &changed).await.unwrap(), [("web.py".to_owned(), door.trim().to_owned())]);
}
