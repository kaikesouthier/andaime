//! What a recipe starts is a part of the product, or only plays it.

use super::super::Service;
use super::*;
use crate::run::prove::loop_tests::{Loop, draft_of_b};
use serde_json::json;

/// A product of a few parts, and beside it a program that plays it.
const PRODUCT: [(&str, &str); 9] = [
    ("server/app.py", "from server import accounts, store\nserve(accounts, store)\n"),
    ("server/accounts.py", "def sign_up(): pass\n"),
    ("server/store.py", "def keep(): pass\n"),
    ("server/mail.py", "def send(): pass\n"),
    ("server/worker.py", "import time\nwhile True: time.sleep(1)\n"),
    ("bin/start", "#!/bin/sh\nexec python3 tools/panel.py\n"),
    ("tools/panel.py", "import http.server\nanswer('running')\n"),
    ("tests/panel_test.py", "import panel\n"),
    ("README.md", "`tools/panel.py` answers like the panel. `server/worker.py` sends the mail.\n"),
];

async fn found(l: &Loop, start: &str) -> Vec<String> {
    let service = |start: &str| Service { name: "app".into(), start: start.into(), ready: "true".into() };
    let recipe = Recipe { start: vec![service(start)], ..Recipe::default() };
    alone(&l.kit.ctx, &recipe, &l.git.rev("side").unwrap()).await.unwrap()
}

#[tokio::test]
async fn a_program_that_only_tests_name_and_that_uses_nothing_of_the_product_is_told_of() {
    let l = Loop::new(&["A"]).await;
    let main = l.git.rev("main").unwrap();
    l.git.commit_all_on(&main, "side", &PRODUCT);
    for start in ["sh ./bin/start", "\"$PWD/bin/start\"", "bin/start && exec python3 tools/panel.py"] {
        assert_eq!(found(&l, start).await, ["tools/panel.py"], "{start}");
    }
    assert!(found(&l, "python3 server/app.py").await.is_empty(), "it uses the others");
    assert!(found(&l, "dist/server && python3 $PROOF/post.py").await.is_empty(), "that is no file of the repository");
    assert_eq!(found(&l, "python3 server/worker.py").await, ["server/worker.py"], "a sign, and no proof");

    let recipe = Recipe {
        start: vec![Service { name: "app".into(), start: "bin/start".into(), ready: "true".into() }],
        ..Recipe::default()
    };
    let told = told(&l.kit.ctx, &recipe, &l.git.rev("side").unwrap(), "send the test back.").await;
    assert!(told.contains("starts `tools/panel.py`") && told.contains("read it, and send the test back."), "{told}");
}

#[tokio::test]
async fn what_the_product_names_or_a_small_product_is_let_pass() {
    let l = Loop::new(&["A"]).await;
    let main = l.git.rev("main").unwrap();
    let mut named = PRODUCT.to_vec();
    named.push(("package.json", "{\"main\": \"tools/panel.py\"}\n"));
    l.git.commit_all_on(&main, "side", &named);
    assert!(found(&l, "bin/start").await.is_empty(), "something of the product names it");
    let direct = "exec python3 tools/panel.py --port 80";
    l.git.commit_all_on(&main, "side", &PRODUCT);
    assert!(found(&l, direct).await.is_empty(), "another way to start it names it, so it is not clear");
    let without: Vec<_> = PRODUCT.into_iter().filter(|(path, _)| *path != "bin/start").collect();
    l.git.commit_all_on(&main, "side", &without);
    assert_eq!(found(&l, direct).await, ["tools/panel.py"], "nothing but a test names it");
    l.git.commit_all_on(&main, "side", &[PRODUCT[2], PRODUCT[6]]);
    assert!(found(&l, "python3 tools/panel.py").await.is_empty(), "two files are no product to compare with");
}

#[tokio::test]
async fn the_auditor_of_a_test_is_told_of_it() {
    let mut l = Loop::new(&["A"]).await;
    let main = l.git.rev("main").unwrap();
    l.git.commit_all_on(&main, "main", &PRODUCT);
    l.bench.of.lock().unwrap().push(("A", 3));
    l.untested("B", 2, &["A"]).await;
    l.look().await;
    let (id, caller) = l.writer("B").await;
    let mut files = draft_of_b();
    let recipe = &mut files.iter_mut().find(|(name, _)| name.ends_with("/recipe.json")).unwrap().1;
    let mut more: serde_json::Value = serde_json::from_str(recipe).unwrap();
    more["start"] = json!([{"name": "panel", "start": "sh bin/start", "ready": "true"}]);
    *recipe = more.to_string();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &files);
    l.bench.notices.lock().unwrap().extend([("no-page", 0), ("lost", 1), ("twice", 2)]);
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&caller, "c1", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    let read = l.kit.script.next_request().await;
    assert!(read.contains("starts `tools/panel.py`") && read.contains("read it, and send the test back"), "{read}");
}
