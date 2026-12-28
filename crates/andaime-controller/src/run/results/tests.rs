//! The two files as git has them: from landing to landing, after a restart, and at a task's end.

use super::*;
use crate::run::testkit::Kit;
use crate::run::tools::testgit::TestGit;

#[tokio::test]
async fn a_file_is_followed_from_landing_to_landing_and_many_are_read_at_once() {
    let kit = Kit::new().await;
    let git = TestGit::new(&kit).await;
    let repos = &kit.ctx.repos;
    let mut head = git.rev(MAIN).unwrap();
    let mut land = |files: &[(&str, &str)]| {
        head = git.commit_all_on(&head, "task/T-1", files);
        git.push(&head, MAIN);
        head.clone()
    };
    let first = land(&[("docs/n.json", "one"), ("docs/found/b.jsonl", "b\n"), ("docs/found/deep/c.jsonl", "c")]);
    let other = land(&[("src/a.rs", "x")]);
    let second = land(&[("docs/n.json", "two\nlines\n"), ("docs/found/a.jsonl", "")]);

    let changes = repos.changes_of("demo", &second, "docs/n.json", 9).await.unwrap();
    assert_eq!(changes.iter().map(|c| &c.commit).collect::<Vec<_>>(), [&second, &first]);
    assert!(changes.iter().all(|c| c.at > 1_600_000_000_000 && !c.subject.is_empty()), "{changes:?}");
    assert_eq!(repos.changes_of("demo", &second, "docs/n.json", 1).await.unwrap().len(), 1);
    assert_eq!(repos.changes_of("demo", &second, "docs/none", 9).await.unwrap(), []);

    let mut ids: Vec<String> = changes.iter().filter_map(|c| c.id.clone()).collect();
    let files = repos.listed("demo", &second, "docs/found").await.unwrap();
    assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["a.jsonl", "b.jsonl"]);
    ids.extend(files.into_iter().map(|f| f.id));
    let is = |t: &str| Held::Bytes(t.as_bytes().to_vec());
    let all = repos.contents("demo", &ids, (99, 99)).await.unwrap();
    assert_eq!(all, [is("two\nlines\n"), is("one"), is(""), is("b\n")]);
    let small = repos.contents("demo", &ids, (3, 99)).await.unwrap();
    assert_eq!(small, [Held::Long, is("one"), is(""), is("b\n")], "what is too long is not read");
    let few = repos.contents("demo", &ids, (99, 12)).await.unwrap();
    assert_eq!(few, [is("two\nlines\n"), Held::Over, is(""), is("b\n")], "and no more than fits in all");
    assert!(repos.contents("demo", &[], (9, 9)).await.unwrap().is_empty());
    assert_eq!(repos.contents("demo", &["0".repeat(40)], (9, 9)).await.unwrap(), [Held::Long]);

    let paths = ["docs/n.json", "docs/found", "docs/none"];
    let before = repos.ids("demo", &other, &paths).await.unwrap();
    let now = repos.ids("demo", &second, &paths).await.unwrap();
    assert!(now[0].is_some() && now[1].is_some() && now[2].is_none(), "{now:?}");
    assert!(before[0] != now[0] && before[1] != now[1]);
    assert_eq!(repos.ids("demo", &first, &paths).await.unwrap(), before, "a landing elsewhere changes neither");
    assert!(repos.ids("demo", "main", &paths).await.is_err());
}

/// The kit's repository, and what its page is read with.
struct Site {
    kit: Kit,
    git: TestGit,
    results: Results,
}

impl Site {
    async fn new() -> Self {
        let kit = Kit::new().await;
        let git = TestGit::new(&kit).await;
        Self { kit, git, results: Results::default() }
    }

    fn repos(&self) -> &Repos {
        &self.kit.ctx.repos
    }

    /// Lands a file as the gate does, a few seconds after what was before.
    async fn land(&self, file: &str, text: &str) -> String {
        let commit = self.git.land(file, text).await;
        self.results.later();
        commit
    }

    async fn stamp(&self) -> Option<Stamp> {
        self.results.stamp(self.repos(), "demo").await.unwrap()
    }

    async fn progress(&self) -> Option<Arc<Progress>> {
        self.results.progress(self.repos(), "demo").await.unwrap()
    }

    async fn findings(&self, ask: Ask) -> Option<Page> {
        self.results.findings(self.repos(), "demo", ask).await.unwrap()
    }

    async fn unreadable(&self, commit: &str, changed: &[&str]) -> Option<String> {
        let changed: Vec<String> = changed.iter().map(|file| (*file).to_owned()).collect();
        unreadable(self.repos(), "demo", commit, &changed).await.unwrap()
    }
}

fn ready(n: u32) -> String {
    format!(
        r#"{{"version": 1, "title": "Cases", "measured": "2026-12-26", "numbers": [{{"label": "Ready", "value": {n}}}]}}"#
    )
}

fn found(id: &str, state: &str) -> String {
    format!(r#"{{"id": "{id}", "title": "<b>{id}</b>", "state": "{state}", "how": ["twice"], "at": "2026-12-26"}}"#)
}

#[tokio::test]
async fn a_project_without_the_files_has_nothing_to_show() {
    let site = Site::new().await;
    assert_eq!(site.stamp().await, None);
    assert!(site.progress().await.is_none() && site.findings(Ask::default()).await.is_none());
    assert_eq!(site.results.stamp(site.repos(), "nowhere").await.unwrap(), None, "a project before its first start");
    site.land("docs/findings/README.md", "how it is written").await;
    assert!(site.findings(Ask::default()).await.is_none(), "no file of findings");
}

#[tokio::test]
async fn the_numbers_follow_main_and_a_bad_file_does_not_take_them_away() {
    let site = Site::new().await;
    site.land(PROGRESS, &ready(1)).await;
    let first = site.stamp().await.unwrap();
    assert!(first.progress.is_some() && first.findings.is_none());
    site.land("src/b.rs", "y = 1\n").await;
    assert_eq!(site.stamp().await.unwrap(), first, "another landing does not make open pages ask");
    let second = site.land(PROGRESS, &ready(2)).await;
    assert_ne!(site.stamp().await.unwrap(), first);
    let p = site.progress().await.unwrap();
    assert_eq!(p.present.as_ref().unwrap().landing.commit, second);
    assert_eq!(p.history.iter().map(|h| h.values[0]).collect::<Vec<_>>(), [Some(1.0), Some(2.0)]);

    let bad = site.land(PROGRESS, "<img src=x onerror=alert(1)>").await;
    let p = site.progress().await.unwrap();
    assert_eq!(p.present.as_ref().unwrap().landing.commit, second, "the last good one stays");
    assert_eq!(p.unread.as_ref().unwrap().since.commit, bad);
    let long = site.land(PROGRESS, &format!("{}{}", ready(3), " ".repeat(progress::MAX_BYTES))).await;
    let p = site.progress().await.unwrap();
    let unread = p.unread.as_ref().unwrap();
    assert!(unread.why.contains("32 KB") && unread.since.commit == bad && long != bad, "{unread:?}");

    // After a restart nothing is known, and all of it is there again.
    let again = Results::default().progress(site.repos(), "demo").await.unwrap().unwrap();
    assert_eq!(again, p);
}

#[tokio::test]
async fn the_history_goes_back_only_so_far() {
    let site = Site::new().await;
    // In one run of git: a few runs for each of so many landings take minutes on a busy machine.
    let mut stream = String::new();
    for n in 0..u32::try_from(progress::LANDINGS).unwrap() + 5 {
        let from = if n == 0 { format!("from {}\n", site.git.rev(MAIN).unwrap()) } else { String::new() };
        let (when, text) = (1_760_000_000 + n, ready(n));
        let len = text.len();
        stream +=
            &format!("commit refs/heads/main\ncommitter t <t@example.invalid> {when} +0000\ndata 5\ncount\n{from}");
        stream += &format!("M 100644 inline {PROGRESS}\ndata {len}\n{text}\n");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stream");
    std::fs::write(&path, stream).unwrap();
    let mut import = std::process::Command::new("git");
    import.arg("--git-dir").arg(site.repos().path("demo").unwrap()).args(["fast-import", "--quiet"]);
    assert!(import.stdin(std::fs::File::open(&path).unwrap()).status().unwrap().success());
    let p = site.progress().await.unwrap();
    assert_eq!(p.history.len(), progress::LANDINGS);
    assert_eq!((p.history[0].values[0], p.history.last().unwrap().values[0]), (Some(5.0), Some(204.0)));
}

#[tokio::test]
async fn findings_are_read_from_all_files_and_kept_only_a_while() {
    let site = Site::new().await;
    let before = site.land("docs/findings/a.jsonl", &found("one", "found")).await;
    let page = site.findings(Ask::default()).await.unwrap();
    assert_eq!(
        (page.commit.as_str(), page.total, page.list[0].finding.title.as_str()),
        (before.as_str(), 1, "<b>one</b>")
    );
    assert_eq!(page.list[0].finding.file, "docs/findings/a.jsonl");
    site.land("docs/findings/b.jsonl", &format!("{}\n{}\noops", found("two", "found"), found("one", "found"))).await;
    site.land("docs/findings/c.jsonl", &"x".repeat(FILE_BYTES + 1)).await;
    site.land("docs/findings/a.jsonl", &found("one", "confirmed")).await;
    let page = site.findings(Ask { since: Some(before.clone()), ..Ask::default() }).await.unwrap();
    assert_eq!((page.total, page.states.confirmed, page.news), (2, 1, Some(2)), "one is new, one was confirmed");
    let told: Vec<String> = page.told.iter().map(Fault::to_string).collect();
    assert_eq!(page.faults, 3, "{told:?}");
    assert!(told[0].starts_with("docs/findings/b.jsonl, line 2: the id \"one\" is in docs/findings/a.jsonl, line 1"));
    assert!(told[2].starts_with("docs/findings/c.jsonl: it holds more than 1 MB"));

    let start = site.git.git(&["rev-list", "--max-parents=0", "main"]);
    let page = site.findings(Ask { since: Some(start), ..Ask::default() }).await.unwrap();
    assert_eq!(page.news, Some(2), "there was no file then");
    for unknown in ["main", "0000000000000000000000000000000000000000"] {
        let page = site.findings(Ask { since: Some(unknown.into()), ..Ask::default() }).await.unwrap();
        assert_eq!(page.news, None, "{unknown} is no commit of main");
    }
    for n in 0..LISTS + 1 {
        site.land("docs/findings/d.jsonl", &found(&format!("n{n}"), "found")).await;
        site.findings(Ask::default()).await.unwrap();
    }
    assert_eq!(site.results.kept().await, LISTS);
}

#[tokio::test]
async fn a_task_hears_at_its_end_what_the_owner_could_not_be_shown() {
    let site = Site::new().await;
    let main = site.git.rev(MAIN).unwrap();
    let findings = "docs/findings/a.jsonl";
    let bad = [(PROGRESS, "{}"), (findings, "oops"), ("src/c.rs", "z")];
    let commit = site.git.commit_all_on(&main, "task/T-9", &bad);
    let why = site.unreadable(&commit, &[PROGRESS, "src/c.rs"]).await.unwrap();
    assert!(why.starts_with("docs/progress.json cannot be shown to the owner: missing field `version`"), "{why}");
    let why = site.unreadable(&commit, &[findings]).await.unwrap();
    assert!(why.contains("docs/findings/a.jsonl, line 1: "), "{why}");
    assert_eq!(site.unreadable(&commit, &["src/c.rs", "docs/findings/README.md"]).await, None);
    let good = site.git.commit_all_on(&main, "task/T-9", &[(PROGRESS, &ready(1)), (findings, &found("a", "found"))]);
    assert_eq!(site.unreadable(&good, &[PROGRESS, findings]).await, None);
    assert_eq!(site.unreadable(&main, &[PROGRESS, findings]).await, None, "it took them away");

    site.land("docs/findings/b.jsonl", &found("one", "found")).await;
    let twice = site.git.commit_on(&site.git.rev(MAIN).unwrap(), "task/T-9", findings, &found("one", "found"));
    let why = site.unreadable(&twice, &[findings]).await.unwrap();
    assert!(why.contains("b.jsonl, line 1: the id \"one\" is in docs/findings/a.jsonl, line 1, already"), "{why}");

    // A project that has used the names for something of its own is left alone.
    let main = site.git.rev(MAIN).unwrap();
    let commit = site.git.commit_all_on(&main, "task/T-9", &bad);
    site.git.move_main(&commit).await;
    let next = site.git.commit_all_on(&commit, "task/T-9", &[(PROGRESS, "{ }"), (findings, "oops\nagain")]);
    assert_eq!(site.unreadable(&next, &[PROGRESS, findings]).await, None);
    let other = site.git.commit_on(&commit, "task/T-9", "docs/findings/c.jsonl", "oops");
    assert!(site.unreadable(&other, &["docs/findings/c.jsonl"]).await.is_some());
}

#[test]
fn the_examples_agents_read_are_in_the_form() {
    let skill = include_str!("../../../../../skills/results/SKILL.md");
    let examples: Vec<&str> = skill.split("```json\n").skip(1).filter_map(|rest| rest.split("```").next()).collect();
    let [numbers, found] = examples[..] else { panic!("{} examples", examples.len()) };
    // The day the examples have, or later.
    let now = now_ms().max(1_798_300_000_000);
    let form = Form::read(numbers.as_bytes(), now).unwrap();
    assert_eq!((form.numbers.len(), form.bars.len()), (3, 2));
    let files = [("a.jsonl".to_owned(), Ok(found.as_bytes().to_vec()))];
    let page = Page::of("main", &Findings::read(&files, now), None, &Ask::default());
    assert_eq!(page.told, []);
    assert_eq!((page.states.confirmed, page.list[0].asked), (1, Some(1)));
    for limit in
        ["at most 32 KB", "at most 4,", "at most 12,", "20,000 lines", "1 MB", "at most 5,", "2,000 characters"]
    {
        assert!(skill.contains(limit) || skill.contains(&limit.replace("at most", "holds at most")), "{limit}");
    }
}

#[test]
fn the_sample_shows_each_state_and_can_be_searched() {
    let text = include_str!("../../../../../panel/demo/findings.jsonl");
    let page = sample("docs/findings/checks.jsonl", text, &Ask::default());
    assert_eq!((page.told, page.total), (Vec::new(), 13));
    let States { found, confirmed, disputed, withdrawn } = page.states;
    assert!(found > 0 && confirmed > 0 && disputed > 0 && withdrawn > 0);
    let question = page.list.iter().find(|row| row.asked == Some(2)).and_then(|row| row.finding.seen.clone()).unwrap();
    let page = sample("a", text, &Ask { question: Some(question.query), ..Ask::default() });
    assert_eq!((page.matching, page.total), (2, 13));
}
