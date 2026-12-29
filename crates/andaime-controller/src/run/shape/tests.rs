use super::{LONG, is_code, left_at, leftovers, stopped, told};
use crate::run::plan::testkit::Kit;
use crate::run::tools::testgit::TestGit;

fn lines(n: usize) -> String {
    "x = 1\n".repeat(n)
}

#[test]
fn only_what_the_project_writes_itself_is_its_code() {
    for file in ["src/web.py", "a.go", "panel/app/globals.css", ".github/scripts/build.sh", "Makefile.py"] {
        assert!(is_code(file), "{file}");
    }
    let others = [
        "package-lock.json",
        "docs/plan.md",
        "node_modules/typescript/lib/typescript.js",
        "web/vendor/pako/inflate.js",
        "static/app.min.js",
        ".baseline/src/web.py",
        ".py",
        "Makefile",
    ];
    for file in others {
        assert!(!is_code(file), "{file}");
    }
}

#[test]
fn leftovers_are_known_by_their_place_or_their_ending() {
    let left = [
        (".t7668_baseline/src/web.py", ".t7668_baseline/"),
        (".tmp_test_step7/data/config.json", ".tmp_test_step7/"),
        ("panel/node_modules/a/b.js", "panel/node_modules/"),
        ("src/__pycache__/web.cpython-313.pyc", "src/__pycache__/"),
        ("t4637.diff", "t4637.diff"),
        ("src/web.py.orig", "src/web.py.orig"),
        ("src/.tmp-web", "src/.tmp-web"),
        ("tmp/t5510.txt", "tmp/"),
        ("data/panel.db", "data/panel.db"),
        ("run/mariadb.pid", "run/mariadb.pid"),
        (".legal375.png", ".legal375.png"),
        ("bench_t7632.py", "bench_t7632.py"),
        ("src/t7575_measure.py", "src/t7575_measure.py"),
        ("tests/_diag_console_tmp.py", "tests/_diag_console_tmp.py"),
    ];
    for (file, at) in left {
        assert_eq!(left_at(file).as_deref(), Some(at), "{file}");
    }
    for file in [
        ".github/workflows/ci.yml",
        ".gitignore",
        "site/.well-known/security.txt",
        "tests/fixtures/home/.ssh/config",
        "src/tmpl/page.html",
        "src/log/mod.rs",
        "patches/next.patch",
        "docs/catalog",
        "docs/decisions/T-1051.md",
        "tests/test_mail_t7336.py",
        "internal/runner/t7372_harm_test.go",
        "tests/fixtures/old.sqlite",
        "testdata/change.diff",
        "src/attempt.rs",
        "public/t1000-server.png",
        "src/tmp_dir.rs",
        ".prettierrc.json",
    ] {
        assert_eq!(left_at(file), None, "{file}");
    }
    let files = ["a.diff", ".work/a", ".work/b/c", "src/a.rs"];
    assert_eq!(leftovers(files.into_iter()), [(".work/".to_owned(), 2), ("a.diff".to_owned(), 1)]);
}

#[tokio::test]
async fn a_builder_is_told_of_the_long_files_it_is_about_to_change() {
    let kit = Kit::new().await;
    let git = TestGit::new(&kit).await;
    git.land("src/web/page.py", &lines(LONG)).await;
    git.land("src/web/data.json", &lines(LONG + 1)).await;
    git.land("src/web/short.py", &lines(LONG - 1)).await;
    let of = async |files: &[&str]| told(&kit.ctx, &files.iter().map(|&f| f.to_owned()).collect::<Vec<_>>()).await;

    let said = of(&["src/web/page.py"]).await.unwrap();
    assert!(said.starts_with("`src/web/page.py` has 800 lines. "), "{said}");
    // A folder or a pattern names what lies in it.
    for pattern in ["src/web/", "src/web/**", "src/**/*.py"] {
        assert_eq!(of(&[pattern]).await.as_ref(), Some(&said), "{pattern}");
    }
    for nothing in [&["src/web/short.py"][..], &["src/web/data.json"], &["src/new.py"], &["resource:db"], &[]] {
        assert_eq!(of(nothing).await, None, "{nothing:?}");
    }
}

#[tokio::test]
async fn who_makes_a_long_file_longer_or_leaves_things_behind_is_stopped_once() {
    let kit = Kit::new().await;
    let git = TestGit::new(&kit).await;
    let main = git.land("src/page.py", &lines(LONG)).await;
    let at = async |sha: &str, others: bool| {
        stopped(&kit.ctx, "T-001", sha, others).await.unwrap().map(|answer| answer.content)
    };

    // A call of what lies elsewhere fits into the long file, and a short one may grow.
    let small = git.commit_all_on(&main, "a", &[("src/page.py", &lines(LONG + 40)), ("src/new.py", &lines(700))]);
    assert_eq!(at(&small, true).await, None);

    let files = [
        ("src/page.py", lines(LONG + 41)),
        ("src/other.py", lines(LONG)),
        (".bench/before.py", lines(3)),
        (".bench/after.py", lines(3)),
        ("a.diff", lines(1)),
        ("data/fence.py", String::new()),
        ("src/page/__init__.py", String::new()),
        ("data/.gitkeep", String::new()),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(file, text)| (*file, text.as_str())).collect();
    let grown = git.commit_all_on(&main, "b", &files);
    // A task that may write nothing but its own files cannot take one apart, but can take its leftovers out.
    let said = stopped(&kit.ctx, "T-002", &grown, false).await.unwrap().unwrap().content;
    assert!(said.contains("`.bench/` (2 files)") && !said.contains("page.py"), "{said}");

    let said = at(&grown, true).await.unwrap();
    for part in [
        "`src/page.py` gets 41 lines longer and has 841 now.",
        "`src/other.py` is new and has 800 lines.",
        "`.bench/` (2 files) looks like something left",
        "`a.diff` looks like",
        "`data/fence.py` is new and empty.",
    ] {
        assert!(said.contains(part), "{part} in {said}");
    }
    assert!(!said.contains("__init__") && !said.contains("gitkeep"), "{said}");
    assert_eq!(at(&grown, true).await, None, "it was asked, and said that it is meant to be so");

    // Something new is asked for by itself, and after that the task is left in peace.
    let again = git.commit_all_on(&grown, "c", &[("b.orig", "x\n")]);
    let said = at(&again, true).await.unwrap();
    assert!(said.contains("`b.orig`") && !said.contains("a.diff"), "{said}");
    let more = git.commit_all_on(&again, "d", &[("c.orig", "x\n")]);
    assert_eq!(at(&more, true).await, None);
}

/// A script with the path of its writer's checkout went to its reviewer three times.
#[tokio::test]
async fn who_names_the_own_checkout_in_what_runs_is_told_so() {
    let kit = Kit::new().await;
    let git = TestGit::new(&kit).await;
    let main = git.land("old.sh", "cd /work/T-001\n").await;
    let files = [
        ("tests/probe.mjs", "import { open } from '/work/T-001/tools/open.mjs';\n"),
        ("tests/other.mjs", "import { open } from '/work/T-0011/tools/open.mjs';\n"),
        ("docs/how.md", "It ran in /work/T-001.\n"),
    ];
    let sha = git.commit_all_on(&main, "a", &files);
    let said = stopped(&kit.ctx, "T-001", &sha, true).await.unwrap().unwrap().content;
    assert!(said.contains("`tests/probe.mjs` names `/work/T-001`."), "{said}");
    for other in ["other.mjs", "how.md", "old.sh"] {
        assert!(!said.contains(other), "{other} in {said}");
    }
    assert!(stopped(&kit.ctx, "T-001", &sha, true).await.unwrap().is_none(), "it is told once");
}

#[tokio::test]
async fn an_answer_without_a_commit_stops_nobody() {
    let kit = Kit::new().await;
    TestGit::new(&kit).await;
    assert!(stopped(&kit.ctx, "T-001", "abc", true).await.unwrap().is_none());
}
