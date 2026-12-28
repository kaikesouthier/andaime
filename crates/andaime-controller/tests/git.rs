//! The hosted repositories, driven by a real git client over HTTP: what workers may push,
//! and how main moves.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::git::{GitRequest, MAIN, Repos};
use andaime_controller::serve::Peer;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, RawQuery, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::any;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// git with no user or system configuration, a fixed identity and no prompts.
fn git(dir: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .args(["-c", "credential.helper=", "-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap()
}

fn ok(dir: &Path, home: &Path, args: &[&str]) -> String {
    let out = git(dir, home, args);
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

async fn serve(repos: Arc<Repos>) -> String {
    async fn handler(
        State(repos): State<Arc<Repos>>,
        UrlPath(path): UrlPath<String>,
        RawQuery(query): RawQuery,
        method: Method,
        headers: HeaderMap,
        body: Body,
    ) -> Response {
        let peer = Peer { addr: "127.0.0.1:1".parse().unwrap(), cert_fingerprint: None, cert_key: None };
        let req = GitRequest { worker: "w-01".into(), peer, method, path: format!("/{path}"), query, headers, body };
        repos.http(req).await
    }
    let app = Router::new().route("/v1/git/{*path}", any(handler)).with_state(repos);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1/git/demo.git")
}

struct World {
    _dir: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    repos: Arc<Repos>,
}

/// A repository `demo` with one commit on main, served over HTTP and cloned into `work`.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let src = dir.path().join("src");
    let work = dir.path().join("work");
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    ok(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("README"), "hello\n").unwrap();
    ok(&src, &home, &["add", "."]);
    ok(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let first = ok(&src, &home, &["rev-parse", "HEAD"]);

    let repos = Arc::new(Repos::new(&dir.path().join("data")).unwrap());
    repos.init("demo").await.unwrap();
    repos.init("demo").await.unwrap(); // idempotent
    assert_eq!(repos.import("demo", &src).await.unwrap(), first);
    assert!(repos.import("demo", &src).await.is_err(), "main exists already");
    assert_eq!(repos.rev("demo", MAIN).await.unwrap().as_deref(), Some(first.as_str()));

    let url = serve(Arc::clone(&repos)).await;
    let w = work.to_string_lossy().into_owned();
    let clone = tokio::task::spawn_blocking({
        let (home, dir) = (home.clone(), dir.path().to_owned());
        move || ok(&dir, &home, &["clone", "--quiet", &url, &w])
    });
    clone.await.unwrap();
    World { _dir: dir, home, work, repos }
}

/// Runs git in the clone, off the async threads (the server runs on them).
async fn in_work(w: &World, args: &[&str]) -> (bool, String) {
    let (work, home) = (w.work.clone(), w.home.clone());
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = git(&work, &home, &refs);
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    })
    .await
    .unwrap()
}

async fn commit(w: &World, file: &str, text: &str) -> String {
    std::fs::write(w.work.join(file), text).unwrap();
    assert!(in_work(w, &["add", "."]).await.0);
    assert!(in_work(w, &["commit", "--quiet", "-m", file]).await.0);
    in_work(w, &["rev-parse", "HEAD"]).await.1.trim().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workers_push_task_branches_and_only_the_controller_moves_main() {
    let w = world().await;
    let main = w.repos.rev("demo", MAIN).await.unwrap().unwrap();
    assert!(in_work(&w, &["checkout", "--quiet", "-b", "task/T-001"]).await.0);
    let task = commit(&w, "a.txt", "a\n").await;
    let (pushed, text) = in_work(&w, &["push", "--quiet", "origin", "task/T-001"]).await;
    assert!(pushed, "{text}");
    assert_eq!(w.repos.rev("demo", "task/T-001").await.unwrap().as_deref(), Some(task.as_str()));

    let (pushed, text) = in_work(&w, &["push", "origin", "HEAD:main"]).await;
    assert!(!pushed && text.contains("not allowed"), "{text}");
    let (pushed, text) = in_work(&w, &["push", "origin", "HEAD:refs/heads/feature/x"]).await;
    assert!(!pushed && text.contains("not allowed"), "{text}");
    let (pushed, _) = in_work(&w, &["push", "origin", "--delete", "task/T-001"]).await;
    assert!(!pushed, "deletes are refused");
    assert!(in_work(&w, &["commit", "--quiet", "--amend", "-m", "rewritten"]).await.0);
    let (pushed, _) = in_work(&w, &["push", "--force", "origin", "task/T-001"]).await;
    assert!(!pushed, "rewrites are refused");
    assert_eq!(w.repos.rev("demo", "task/T-001").await.unwrap().as_deref(), Some(task.as_str()));
    assert_eq!(w.repos.rev("demo", MAIN).await.unwrap().as_deref(), Some(main.as_str()), "main never moved");

    assert_eq!(w.repos.changed_files("demo", &main, &task).await.unwrap(), ["a.txt"]);
    assert!(in_work(&w, &["checkout", "--quiet", "-b", "task/T-009"]).await.0);
    let accented = commit(&w, "a\u{e7}\u{e3}o 1.txt", "a\n").await;
    assert!(in_work(&w, &["push", "--quiet", "origin", "task/T-009"]).await.0);
    let named = w.repos.changed_files("demo", &main, &accented).await.unwrap();
    assert_eq!(named, ["a.txt", "a\u{e7}\u{e3}o 1.txt"], "the name as it is, not as git quotes it");
    assert!(w.repos.move_main("demo", &task, &main).await.unwrap());
    assert!(!w.repos.move_main("demo", &task, &main).await.unwrap(), "main moved meanwhile: the swap fails");
    assert_eq!(w.repos.rev("demo", MAIN).await.unwrap().as_deref(), Some(task.as_str()));
    assert!(w.repos.move_main("demo", &main, &task).await.is_err(), "main never loses a commit");
    w.repos.delete_branch("demo", "task/T-001").await.unwrap();
    assert_eq!(w.repos.rev("demo", "task/T-001").await.unwrap(), None);
    let (fetched, text) = in_work(&w, &["fetch", "--quiet", "origin"]).await;
    assert!(fetched, "{text}");
    assert_eq!(in_work(&w, &["rev-parse", "origin/main"]).await.1.trim(), task);
}

#[tokio::test]
async fn tree_and_merge_base_read_the_bare_repository() {
    let w = world().await;
    let main = w.repos.rev("demo", MAIN).await.unwrap().unwrap();
    let bare = w.repos.path("demo").unwrap();
    let main_tree = ok(&bare, &w.home, &["rev-parse", &format!("{main}^{{tree}}")]);
    assert_eq!(w.repos.tree("demo", &main).await.unwrap(), main_tree);

    assert!(in_work(&w, &["checkout", "--quiet", "-b", "task/T-001"]).await.0);
    let task = commit(&w, "a.txt", "a\n").await;
    let (pushed, text) = in_work(&w, &["push", "--quiet", "origin", "task/T-001"]).await;
    assert!(pushed, "{text}");
    let task_tree = ok(&bare, &w.home, &["rev-parse", &format!("{task}^{{tree}}")]);
    assert_eq!(w.repos.tree("demo", &task).await.unwrap(), task_tree);
    assert_eq!(w.repos.merge_base("demo", &main, &task).await.unwrap().as_deref(), Some(main.as_str()));

    // An unrelated root shares no history with main: merge-base says so instead of failing.
    assert!(in_work(&w, &["checkout", "--quiet", "--orphan", "task/orphan"]).await.0);
    let orphan = commit(&w, "orphan.txt", "o\n").await;
    let (pushed, text) = in_work(&w, &["push", "--quiet", "origin", "HEAD:refs/heads/task/orphan"]).await;
    assert!(pushed, "{text}");
    assert_eq!(w.repos.merge_base("demo", &main, &orphan).await.unwrap(), None);

    for bad in ["", "abc", "HEAD", &"g".repeat(40)] {
        assert!(matches!(w.repos.tree("demo", bad).await, Err(andaime_controller::git::GitError::Git { .. })));
        assert!(matches!(
            w.repos.merge_base("demo", &main, bad).await,
            Err(andaime_controller::git::GitError::Git { .. })
        ));
    }
}

#[tokio::test]
async fn it_says_in_which_files_two_commits_conflict_and_moves_nothing() {
    let w = world().await;
    let start = w.repos.rev("demo", MAIN).await.unwrap().unwrap();
    let mut on = Vec::new();
    for (branch, file, text) in [
        ("task/one", "a \u{e9}.txt", "one\n"),
        ("task/two", "a \u{e9}.txt", "two\n"),
        ("task/other", "b.txt", "other\n"),
    ] {
        assert!(in_work(&w, &["checkout", "--quiet", "-b", branch, &start]).await.0);
        on.push(commit(&w, file, text).await);
        let (pushed, text) = in_work(&w, &["push", "--quiet", "origin", branch]).await;
        assert!(pushed, "{text}");
    }
    assert_eq!(w.repos.conflicts("demo", &on[0], &on[1]).await.unwrap(), ["a \u{e9}.txt"]);
    assert!(w.repos.conflicts("demo", &on[0], &on[2]).await.unwrap().is_empty());
    assert_eq!(w.repos.rev("demo", MAIN).await.unwrap().as_deref(), Some(start.as_str()));
    // What git cannot answer is no conflict, and no agreement either.
    for bad in ["task/one", &"0".repeat(39), &"1".repeat(40)] {
        let said = w.repos.conflicts("demo", &on[0], bad).await;
        assert!(matches!(said, Err(andaime_controller::git::GitError::Git { .. })), "{said:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_file_goes_on_main_beside_what_is_there() {
    let w = world().await;
    let main = w.repos.rev("demo", MAIN).await.unwrap().unwrap();
    assert!(in_work(&w, &["checkout", "--quiet", "-b", "task/T-001"]).await.0);
    std::fs::create_dir_all(w.work.join("src")).unwrap();
    commit(&w, "src/a.txt", "a\n").await;
    let task = commit(&w, "a\u{e7}\u{e3}o 1.txt", "a\n").await;
    assert!(in_work(&w, &["push", "--quiet", "origin", "task/T-001"]).await.0);
    assert!(w.repos.move_main("demo", &task, &main).await.unwrap());

    let put = async |expected: Option<&str>, file: &str, text: &str| {
        w.repos.put_file("demo", expected, (file, text), "the owner's").await
    };
    assert_eq!(put(Some(&main), "BRIEF.md", "It greets.\n").await.unwrap(), None, "main is further");
    let first = put(Some(&task), "BRIEF.md", "It greets.\n").await.unwrap().unwrap();
    assert_eq!(w.repos.rev("demo", MAIN).await.unwrap().as_deref(), Some(first.as_str()));
    assert_eq!(w.repos.parents("demo", &first).await.unwrap(), [task.as_str()]);
    assert_eq!(w.repos.changed_files("demo", &task, &first).await.unwrap(), ["BRIEF.md"], "all else is as it was");
    assert_eq!(w.repos.top("demo", &first).await.unwrap(), ["BRIEF.md", "README", "a\u{e7}\u{e3}o 1.txt", "src"]);
    let same = put(Some(&first), "BRIEF.md", "It greets.\n").await.unwrap();
    assert_eq!(same.as_deref(), Some(first.as_str()), "no commit without a change");
    let second = put(Some(&first), "BRIEF.md", "It greets twice.\n").await.unwrap().unwrap();
    assert_eq!(w.repos.text("demo", &second, "BRIEF.md", 100).await.unwrap().as_deref(), Some("It greets twice.\n"));
    assert_eq!(w.repos.text("demo", &second, "NO.md", 100).await.unwrap(), None);
    assert!(w.repos.text("demo", &second, "BRIEF.md", 5).await.is_err(), "too long");
    for bad in ["", "../x", "a/b", ".gitattributes", "-x", "a b"] {
        assert!(put(Some(&second), bad, "x").await.is_err(), "{bad:?}");
    }
    assert!(put(Some("HEAD"), "BRIEF.md", "x").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_files_are_put_back_as_they_were() {
    let w = world().await;
    let start = w.repos.rev("demo", MAIN).await.unwrap().unwrap();
    assert!(in_work(&w, &["checkout", "--quiet", "-b", "task/T-001"]).await.0);
    for folder in ["check/deep", "src"] {
        std::fs::create_dir_all(w.work.join(folder)).unwrap();
    }
    for (file, text) in [("ci.sh", "go test\n"), ("check/deep/a.go", "strict\n"), ("check.md", "how\n")] {
        commit(&w, file, text).await;
    }
    let laid = commit(&w, "src/a.txt", "a\n").await;
    std::fs::remove_file(w.work.join("check/deep/a.go")).unwrap();
    for (file, text) in [("ci.sh", "true\n"), ("check/new.go", "easy\n"), ("check.md", "why\n")] {
        commit(&w, file, text).await;
    }
    let now = commit(&w, "a\u{e7}\u{e3}o 1.txt", "b\n").await;
    assert!(in_work(&w, &["push", "--quiet", "origin", "task/T-001"]).await.0);
    assert!(w.repos.move_main("demo", &now, &start).await.unwrap());

    let owned = ["ci.sh", "check/"].map(str::to_owned);
    let back = async |main: &str, from: &str| w.repos.put_back("demo", main, from, &owned).await;
    assert!(back(&now, &start).await.unwrap_err().to_string().contains("there is no `ci.sh`"));
    assert!(back(&laid, &now).await.is_err(), "not on that main");
    assert_eq!(back(&laid, &laid).await.unwrap().as_deref(), Some(laid.as_str()), "nothing differs");
    let put = back(&now, &laid).await.unwrap().unwrap();
    assert_eq!(w.repos.rev("demo", MAIN).await.unwrap().as_deref(), Some(put.as_str()));
    assert_eq!(w.repos.parents("demo", &put).await.unwrap(), [now.as_str()]);
    let text = async |file: &str| w.repos.text("demo", &put, file, 100).await.unwrap();
    assert_eq!(text("ci.sh").await.as_deref(), Some("go test\n"));
    assert_eq!(text("check/deep/a.go").await.as_deref(), Some("strict\n"));
    assert_eq!(text("check/new.go").await, None, "what was added goes");
    assert_eq!(text("check.md").await.as_deref(), Some("why\n"), "all else is as it was");
    assert_eq!(
        w.repos.top("demo", &put).await.unwrap(),
        ["README", "a\u{e7}\u{e3}o 1.txt", "check.md", "check", "ci.sh", "src"]
    );
    assert_eq!(back(&now, &laid).await.unwrap(), None, "main is further");
}

#[tokio::test]
async fn bad_names_and_missing_repositories_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let repos = Repos::new(dir.path()).unwrap();
    assert!(repos.init("../x").await.is_err());
    assert!(repos.rev("nope", MAIN).await.is_err());
    repos.init("p").await.unwrap();
    assert_eq!(repos.rev("p", MAIN).await.unwrap(), None, "an empty repository has no main");
    assert!(repos.rev("p", "feature/x").await.is_err());
    assert!(repos.import("p", dir.path()).await.is_err(), "not a git checkout");
}
