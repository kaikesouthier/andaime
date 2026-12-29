use super::skill::{PARTS, plain};
use super::*;
use crate::run::{Caller, ControllerTool};
use serde_json::{Value, json};

/// A skill `name` for `goes_with`, or for nothing when that is empty.
fn made(name: &str, goes_with: &str, own: bool) -> Arc<Skill> {
    let goes_with = if goes_with.is_empty() { String::new() } else { format!("\nmetadata:\n  for: {goes_with}") };
    let file = format!("---\nname: {name}\ndescription: About {name}{goes_with}\n---\n# {name}\n\nText.");
    Arc::new(Skill::read(&file, Vec::new(), own).unwrap())
}

fn names(skills: &[Arc<Skill>]) -> Vec<&str> {
    skills.iter().map(|s| s.name.as_str()).collect()
}

/// The sizes `skills/README.md` asks for.
const TEXT_AT_MOST: usize = 5_500;
const PART_AT_MOST: usize = 8_000;
const PARTS_AT_MOST: usize = 4;

#[test]
fn those_andaime_comes_with_can_be_used() {
    assert!(FILES.len() >= 3, "{}", FILES.len());
    assert!(FILES.iter().map(|(folder, ..)| folder).is_sorted());
    for (folder, text, parts) in FILES {
        let read = Skill::read(text, Vec::new(), false).unwrap_or_else(|why| panic!("skills/{folder}: {why}"));
        assert_eq!(read.name, *folder, "a skill is called what its folder is");
        let size = plain(text).len();
        assert!(size <= TEXT_AT_MOST, "skills/{folder}/SKILL.md holds {size} bytes; at most {TEXT_AT_MOST}");
        assert!(parts.len() <= PARTS_AT_MOST, "skills/{folder} has {} parts", parts.len());

        // It names every part it has, and has every part it names.
        let more = read.text.split_once("\n## More\n").map_or("", |(_, more)| more);
        for (part, text) in *parts {
            let size = plain(text).trim().len();
            assert!((1..=PART_AT_MOST).contains(&size), "skills/{folder}/references/{part}.md holds {size} bytes");
            assert!(more.contains(&format!("{PARTS}{part}.md")), "skills/{folder} does not name its part {part}");
        }
        for named in more.split(PARTS).skip(1).filter_map(|rest| rest.split_once(".md")) {
            assert!(parts.iter().any(|(part, _)| *part == named.0), "skills/{folder} names no part `{}`", named.0);
        }
    }
    assert_eq!(BUILT_IN.len(), FILES.len());
}

#[test]
fn a_skill_written_for_other_agents_can_be_read() {
    let file = "---\r\nname: pdf-forms\r\ndescription: >-\r\n  Fills in forms:\r\n  all of them.\r\nlicense: MIT\r\n---\r\n# Forms\r\n\r\nText.\r\n";
    let skill = Skill::read(file, Vec::new(), true).unwrap();
    assert_eq!((skill.name.as_str(), skill.about.as_str()), ("pdf-forms", "Fills in forms: all of them."));
    assert!(matches!(skill.goes_with, For::Asked) && skill.text == "# Forms\n\nText.");
    let with = |top: &str| Skill::read(&format!("---\n{top}\n---\ntext"), Vec::new(), true);
    for bad in ["name: A b\ndescription: x", "name: a", "name: a\ndescription: b\nmetadata:\n  for: \"[\""] {
        assert!(with(bad).is_err(), "{bad}");
    }
    assert!(Skill::read("# No top", Vec::new(), true).is_err());
}

#[test]
fn file_patterns_may_stand_in_quotes() {
    for goes_with in ["\"*.sql db/**\"", "'*.sql db/**'", "*.sql db/**"] {
        let skill = made("databases", goes_with, false);
        assert_eq!(skill.comes(), (Comes::Files, &["*.sql".to_owned(), "db/**".to_owned()][..]), "{goes_with}");
        let files = ["db/seed.txt", "core/a.sql", "core/a.py"].map(str::to_owned);
        assert_eq!(skill.goes_with.covers(&files, &Pages::default()), 2, "{goes_with}");
    }
}

#[test]
fn a_part_opens_by_any_of_its_names_and_changes_the_version() {
    let file = "---\nname: databases\ndescription: Data\n---\n# Databases\n\n## More\n\n- `references/locks.md`: waits";
    let with = |parts: &[(&str, &str)]| {
        Skill::read(file, parts.iter().map(|(name, text)| Part::read(name, text)).collect(), false).unwrap()
    };
    let bare = with(&[]);
    assert_eq!(bare.version, Playbook { name: String::new(), text: bare.text.clone() }.version(), "as before parts");
    assert_eq!(bare.open("").unwrap(), bare.text);
    assert!(bare.open("locks").unwrap_err().contains("has no parts"));

    let skill = with(&[("locks", "# Locks\r\n\r\nWait.\r\n"), ("moves", "Step by step.")]);
    for name in ["locks", "locks.md", "references/locks.md"] {
        assert_eq!(skill.open(name).unwrap(), "# Locks\n\nWait.", "{name}");
    }
    assert!(skill.open("").unwrap().ends_with("Parts, to open with `part`: `locks`, `moves`."));
    let unknown = skill.open("references/keys.md").unwrap_err();
    assert_eq!(unknown, "the skill `databases` has no part `keys`. It has: `locks`, `moves`");

    let changed = with(&[("locks", "# Locks\n\nWait longer."), ("moves", "Step by step.")]);
    let same = with(&[("locks", "# Locks\n\nWait."), ("moves", "Step by step.")]);
    assert!(skill.version == same.version && skill.version != changed.version && skill.version != bare.version);
}

#[test]
fn a_task_gets_what_fits_its_files() {
    let skills = [
        made("backend", "programs", false),
        made("databases", "\"*.sql db/**\"", false),
        made("frontend", "pages", false),
        made("looks", "pages", false),
        made("money", "", false),
        made("research", "research", false),
    ];
    let picked = |research, files: &[&str]| {
        let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
        fitting(&skills, research, &files, &Pages::default()).iter().map(|s| s.name.clone()).collect::<Vec<_>>()
    };
    assert_eq!(picked(false, &["site/a.css", "site/b.html"]), ["frontend", "looks"]);
    assert_eq!(picked(false, &["core/ledger.py", "core/a.go"]), ["backend"]);
    assert_eq!(picked(false, &["app/page.tsx", "app/list.tsx", "app/api/route.ts"]), ["frontend", "backend"]);
    assert_eq!(picked(false, &["migrations/0004_x.sql"]), ["databases", "backend"], "the one that names it first");
    assert_eq!(picked(true, &["docs/research/a.md"]), ["research"]);
    assert!(picked(false, &["LICENSE", "data.bin"]).is_empty());
    let many: Vec<String> = (0..9).map(|n| format!("app/{n}.tsx")).chain(["build.sh".to_owned()]).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    assert_eq!(picked(false, &many), ["frontend", "looks"], "one script among many pages");
}

#[test]
fn a_task_gets_the_standards_for_its_files() {
    let text = "Trust first.\n\n## Look\nfor: pages\n\nOne grid.\n\n## Money\nfor: core/ledger* *.sql\nWhole cents.\n\n\
                    ## Sources\nfor: research\nTwo each.\n\n## Proof\nNo check may skip.\n```\n## not a heading\n```\n";
    let all = Playbook { name: "What counts".into(), text: text.into() };
    let of = |research, files: Option<&[&str]>| {
        let files: Option<Vec<String>> = files.map(|f| f.iter().map(|f| (*f).to_owned()).collect());
        standards_for(&all, research, files.as_deref(), &Pages::default()).text
    };
    let page = of(false, Some(&["site/a.css"]));
    assert!(
        page.starts_with("Trust first.") && page.contains("## Look\n\nOne grid.") && !page.contains("for:"),
        "{page}"
    );
    assert!(page.contains("## Proof\nNo check may skip.\n```\n## not a heading\n```"), "{page}");
    assert!(!page.contains("Whole cents") && page.contains("of other files: Money, Sources."), "{page}");
    assert!(of(false, Some(&["db/x.sql"])).contains("Whole cents."));
    let research = of(true, Some(&["docs/research/a.md"]));
    assert!(research.contains("Two each.") && !research.contains("One grid."), "{research}");
    let unknown = of(false, Some(&[]));
    assert!(unknown.contains("One grid.") && unknown.contains("Whole cents."), "nothing says it is not needed");
    assert!(!of(false, None).contains("One grid."), "it changes no file of the project");

    assert!(check_standards(text).is_ok());
    assert!(check_standards("## Look\nfor: [").unwrap_err().contains("the section `Look`"));
    let plain = Playbook { name: "n".into(), text: "## A\nText for: all".into() };
    assert_eq!(standards_for(&plain, false, Some(&[]), &Pages::default()).text, plain.text);
}

#[test]
fn what_the_project_wrote_comes_first() {
    let own = "---\nname: ledger\ndescription: Money\nmetadata:\n  for: core/ledger*\n---\n# Ledger\n```sh\n# all\nmake\n```\nCount twice.\n\n## More\n\n- `references/rounding.md`: cents\n\n## Last\n\nSee.";
    let own = Skill::read(own, vec![Part::read("rounding", "Half up.")], true).unwrap();
    let skills = [made("backend", "programs", false), made("frontend", "pages", false), Arc::new(own)];
    let files = ["core/a.py", "core/b.py", "core/ledger.py"].map(str::to_owned);
    let with = fitting(&skills, false, &files, &Pages::default());
    assert_eq!(names(&with), ["ledger", "backend"]);

    let told = for_agent(&with, &skills[1..2]);
    for part in [
        "### ledger\n",
        "```sh\n# all\nmake\n```\nCount twice.",
        "#### More\n",
        "### backend",
        "- `frontend`: About frontend",
        "give its `name` and `part`",
    ] {
        assert!(told.to_lowercase().contains(&part.to_lowercase()), "{part}: {told}");
    }
    assert!(!for_agent(&skills[..2], &[]).contains("`part`"), "none of them has any");
    let judged = for_auditor(&with).unwrap();
    assert!(judged.contains("Count twice.") && judged.contains("#### Last\n\nSee."), "{judged}");
    assert!(!judged.contains("rounding"), "who cannot open a part is not told of it: {judged}");
    assert!(for_auditor(&[]).is_none());
    assert_eq!(ids(&with)[0].split_once('@').unwrap().1.len(), 8);
}

#[tokio::test]
async fn a_project_brings_its_own_and_a_folder_is_looked_into() {
    let kit = crate::run::testkit::Kit::new().await;
    let git = crate::run::tools::testgit::TestGit::new(&kit).await;
    let own = "---\nname: backend\ndescription: Ours\nmetadata:\n  for: programs\n---\nAs we do it.";
    let long = "x".repeat(MAX_TEXT + 1);
    let files = [
        (".agents/skills/backend/SKILL.md", own),
        (".agents/skills/backend/more.md", "not a skill"),
        (".agents/skills/backend/references/queues.md", "One at a time."),
        (".agents/skills/backend/references/long.md", &long),
        (".agents/skills/broken/SKILL.md", "no top"),
        ("core/api/a.py", "1"),
        ("core/tests/test_a.py", "2"),
        ("web/parts/a.css", "3"),
    ];
    let main = git.commit_all_on(&git.rev("main").unwrap(), "task/T-9", &files);
    git.push(&main, "main");

    let id = kit.add_task("Mend the core").await;
    let mut task = kit.ctx.store.task(&id).await.unwrap().unwrap();
    task.data.files = vec!["core/**".into()];
    let (with, rest) = of_task(&kit.ctx, &task, &[]).await;
    assert_eq!((names(&with)[0], with[0].own, with[0].parts.len()), ("backend", true, 1));
    assert!(names(&rest).contains(&"frontend") && !names(&rest).contains(&"backend"), "{:?}", names(&rest));
    task.data.files = vec!["web/parts/**".into()];
    assert!(names(&of_task(&kit.ctx, &task, &[]).await.0).contains(&"frontend"));
    assert_eq!(of_task(&kit.ctx, &task, &["core/api/a.py".into()]).await.0[0].name, "backend", "what it changed");
    task.data.files.clear();
    let any = files_of(&kit.ctx, &task, &[]).await;
    assert!(any.contains(&"core/api/a.py".into()) && any.contains(&"web/parts/a.css".into()), "{any:?}");
    assert!(!any.contains(&"core/tests/test_a.py".into()), "{any:?}");
    assert_eq!(of_task(&kit.ctx, &task, &[]).await.0.len(), 2, "it may change any file, so it reads two");
    task.kind = "research".into();
    assert!(files_of(&kit.ctx, &task, &[]).await.is_empty());
}

#[tokio::test]
async fn a_skill_for_files_nobody_has_is_not_named_but_opens() {
    let kit = crate::run::testkit::Kit::new().await;
    let git = crate::run::tools::testgit::TestGit::new(&kit).await;
    let own = "---\nname: ledgers\ndescription: Money\nmetadata:\n  for: \"*.ledger books/**\"\n---\nCount twice.";
    let main = git.commit_all_on(&git.rev("main").unwrap(), "task/T-9", &[(".agents/skills/ledgers/SKILL.md", own)]);
    git.push(&main, "main");
    let id = kit.add_task("Mend the core").await;
    let mut task = kit.ctx.store.task(&id).await.unwrap().unwrap();
    let told = async |task: &TaskRow, changed: &[String]| {
        let (with, rest) = of_task(&kit.ctx, task, changed).await;
        with.iter().chain(&rest).any(|s| s.name == "ledgers")
    };
    task.data.files = vec!["core/a.py".into()];
    assert!(!told(&task, &[]).await, "no file of the project or the task is one");
    let known = kit.ctx.known.skills.at(&main).expect("what main holds is remembered");
    assert!(Arc::ptr_eq(&known, &on_main(&kit.ctx).await), "and not read again");
    task.data.files = vec!["core/a.py".into(), "books/**".into()];
    assert!(told(&task, &[]).await, "the task will make some");
    task.data.files = vec!["core/a.py".into()];
    assert!(told(&task, &["books/2026.txt".into()]).await, "it made one");
    task.data.description = "Write the sums to `books/sums.txt`.".into();
    assert!(told(&task, &[]).await, "it is asked for one");
    task.data.description.clear();

    let more = git.commit_all_on(&main, "task/T-10", &[("old/a.ledger", "1")]);
    git.push(&more, "main");
    assert!(told(&task, &[]).await, "main has one now");

    let caller = Caller { agent: "a".into(), session: 1, role: andaime_agent::Role::Builder, task: Some(id.clone()) };
    let read = async |args: Value| ReadSkill.call(&kit.ctx, &caller, "x", &args).await;
    assert_eq!(read(json!({"name": "ledgers"})).await.content, "Count twice.");
    let none = read(json!({"name": "cooking"})).await;
    assert!(none.is_error && none.content.contains("There are: ") && none.content.contains("ledgers"), "{none:?}");
    assert!(read(json!({"name": "ledgers", "part": "keys"})).await.is_error);

    // What it opened is kept once, and not what it came with.
    let opened = async || kit.ctx.store.task(&id).await.unwrap().unwrap();
    let ledgers = known.skills.iter().find(|s| s.name == "ledgers").unwrap().id();
    read(json!({"name": "ledgers"})).await;
    assert_eq!(opened().await.data.skills_opened, std::slice::from_ref(&ledgers));
    let backend = known.skills.iter().find(|s| s.name == "backend").unwrap();
    kit.ctx.store.set_task_skills(&id, &ids(std::slice::from_ref(backend))).await.unwrap();
    read(json!({"name": "backend"})).await;
    let kept = opened().await;
    assert_eq!((kept.data.skills, kept.data.skills_opened), (vec![backend.id()], vec![ledgers]));
    assert_eq!(kept.title, "Mend the core");
}
