use super::*;
use crate::hub::testing::enroll_as;
use crate::run::gate::{ExecCall, GateWorker};
use crate::run::plan::testkit::Kit;
use crate::run::tools::testgit::TestGit;
use andaime_store::{NewExec, TaskRow, TaskState};
use async_trait::async_trait;
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

fn fault(says: &str, places: &[&str]) -> Fault {
    let places = places.iter().map(|p| (*p).to_owned()).collect();
    Fault { kind: "x".into(), says: says.into(), places, to: None, tour: 0 }
}

#[test]
fn no_kind_of_fault_takes_the_room_of_the_others() {
    let mut faults: Vec<Fault> = (0..20).map(|n| fault(&format!("page {n} is in English"), &["/"])).collect();
    faults.push(Fault { kind: "cut_text".into(), ..fault("the button is cut off", &["/"]) });
    let says: Vec<String> = chosen(faults).into_iter().map(|f| f.says).collect();
    assert_eq!(
        (says.len(), says[3].as_str(), says[4].as_str()),
        (NAMED, "page 3 is in English", "the button is cut off")
    );
    assert_eq!(says[5], "page 4 is in English", "what is left over fills the room");
}

#[test]
fn a_fault_on_several_pages_is_one_fault() {
    let mut faults = Vec::new();
    let found = |page: &str, says: &str| json!({"page": page, "at": "1440 px, light", "kind": "x", "says": says});
    for found in [vec![found("/", "cut"), found("/a", "cut"), found("/a", "pale")], vec![found("/", "cut")]] {
        note(&mut faults, &ToolOutput::ok("seen").with_metadata(json!({"found": found})), 0, true);
    }
    let phone = json!({"found": [{"page": "/a", "at": "375 px, light", "kind": "x", "says": "9 px too wide"},
                                     {"page": "/a", "at": "1440 px, light", "kind": "x", "says": "80 px too wide"}]});
    let mut twice = Vec::new();
    note(&mut twice, &ToolOutput::ok("seen").with_metadata(phone), 0, true);
    assert_eq!(twice, [fault("9 px too wide", &["/a at 375 px, light", "/a at 1440 px, light"])]);
    note(&mut faults, &ToolOutput::ok("an older worker names none"), 0, true);
    let alone = json!({"found": [{"page": "/", "at": "x", "kind": "failed_request", "says": "no answer"}]});
    note(&mut faults, &ToolOutput::ok("seen").with_metadata(alone.clone()), 0, true);
    let at = ["/ at 1440 px, light", "/a at 1440 px, light"];
    assert_eq!(faults, [fault("cut", &at), fault("pale", &at[1..])]);
    note(&mut faults, &ToolOutput::ok("seen").with_metadata(alone), 0, false);
    assert_eq!(faults.len(), 3, "a site of files needs nothing else to run");
    assert_eq!(fault("`a` is 12 px too wide", &[]).key(), fault("`a` is 9 px too wide", &[]).key());
}

#[test]
fn the_task_names_each_fault_once_and_only_the_ways_to_them() {
    let tour = |start: &str, pages: &[&str]| Tour {
        how: json!({"build": "make", "root": start}).as_object().unwrap().clone(),
        pages: pages.iter().map(|p| (*p).to_owned()).collect(),
    };
    let tours = [tour("site", &["/", "/a"]), tour("panel", &["/users"])];
    let places: Vec<String> = (0..8).map(|n| format!("/a at {n} px, light")).collect();
    let places: Vec<&str> = places.iter().map(String::as_str).collect();
    let text = told(&[fault("The button is cut off", &places)], &tours);
    assert!(text.contains("1. The button is cut off\n   Seen on `/a at 0 px, light`"), "{text}");
    assert!(text.contains("and 2 more.") && text.contains(r#""root":"site""#), "{text}");
    assert!(!text.contains("panel"), "nothing is wrong there: {text}");
    assert_eq!(tours[0].look(&["/".into()], &WIDTHS, false).get("build"), None, "it is built once");
    assert_eq!(tours[0].look(&["/".into()], &WIDTHS, true)["widths"], json!([375, 1440]));
}

/// A worker that shows pages: it finds what `found` says and keeps what it was asked.
#[derive(Default)]
struct Shows {
    found: Mutex<Vec<Value>>,
    asked: Mutex<Vec<Value>>,
    /// The product cannot be built.
    unbuilt: Mutex<bool>,
    /// The pages it has.
    opened: Vec<&'static str>,
    /// A program that it does not have.
    without: Option<&'static str>,
    /// A program that knows no session it is shown: every page of it is the sign-in page.
    signs_out: Option<&'static str>,
}

#[async_trait]
impl GateExec for Shows {
    fn workers(&self) -> Vec<String> {
        vec!["blind".into(), "w-1".into()]
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        Some(GateWorker { look: worker == "w-1", ..GateWorker::default() })
    }

    async fn exec(&self, call: ExecCall, _: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert_eq!(call.worker, "w-1");
        if call.tool == "repo" {
            return Ok(ToolOutput::ok(json!({"head": call.input["commit"], "clean": true}).to_string()));
        }
        assert_eq!(call.tool, "look");
        let missing = self.without.is_some_and(|name| call.input["start"] == name);
        let signs_out = self.signs_out.is_some_and(|name| call.input["start"] == name);
        let away = json!([{"page": call.input["pages"][0], "kind": "sign_in", "says": "this is the sign-in page"}]);
        self.asked.lock().unwrap().push(call.input);
        if *self.unbuilt.lock().unwrap() || missing {
            return Ok(ToolOutput::error("The build failed"));
        }
        let found = if signs_out { away } else { json!(self.found.lock().unwrap().clone()) };
        Ok(ToolOutput::ok("seen").with_metadata(json!({"looked": true, "found": found, "opened": self.opened})))
    }
}

impl Shows {
    fn asked(&self) -> Vec<Value> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

/// Seen live: pages that somebody had opened on a branch were asked for in the same way for hours, on a main
/// that had no such program, and nobody opened them. The same where only the sign-in page came up.
#[tokio::test]
async fn a_page_that_main_does_not_show_in_one_way_is_opened_in_another_the_next_time() {
    opened_in_another(Shows { without: Some("branch.py"), ..Shows::default() }).await;
    opened_in_another(Shows { signs_out: Some("branch.py"), ..Shows::default() }).await;
}

async fn opened_in_another(shows: Shows) {
    let kit = Kit::new().await;
    let git = TestGit::new(&kit).await;
    let shows = Arc::new(shows);
    let walker = Walker { ctx: kit.ctx.clone(), exec: Arc::clone(&shows) as Arc<dyn GateExec> };
    kit.add_agent("builder-01").await;
    let worker = enroll_as(&kit.ctx.store, "w-1").await;
    let look = |start: &str, page: &str| json!({"start": start, "port": 1, "pages": [page]});
    let looks =
        [look("web.py", "/"), look("web.py", "/users"), look("branch.py", "/users"), look("branch.py", "/users")];
    for (n, input) in looks.into_iter().enumerate() {
        let id = format!("builder-01.1.1.{n}");
        let new = NewExec {
            id: Some(id.clone()),
            worker_id: worker.clone(),
            tool: "look".into(),
            input,
            cwd: Some("agents/builder-01/T-1".into()),
            timeout_secs: 1,
            requested_by: "builder-01".into(),
        };
        kit.ctx.store.create_exec(new).await.unwrap();
        let seen = ToolOutput::ok("seen").with_metadata(json!({"looked": true}));
        kit.ctx.store.finish_exec(&id, &seen, 1).await.unwrap();
    }
    let starts = |asked: Vec<Value>| {
        let mut starts: Vec<String> = asked.iter().map(|a| format!("{} {}", a["start"], a["pages"])).collect();
        starts.sort();
        starts
    };
    walker.go().await.unwrap();
    assert_eq!(starts(shows.asked()), [r#""branch.py" ["/users"]"#, r#""web.py" ["/"]"#]);
    later(&walker).await;
    git.land("src/b.rs", "b = 1\n").await;
    walker.go().await.unwrap();
    let pages = starts(shows.asked()).concat();
    assert!(!pages.contains("branch.py") && pages.contains("/users"), "{pages}");
}

/// Lets the half hour pass that has to lie between two walks.
async fn later(walker: &Walker) {
    let text = walker.ctx.store.meta(&walker.key()).await.unwrap().unwrap();
    let memory: Memory = serde_json::from_str(&text).unwrap();
    walker.keep(&Memory { at: 0, ..memory }).await.unwrap();
}

async fn tasks(walker: &Walker) -> Vec<TaskRow> {
    let mut tasks = walker.ctx.store.tasks(walker.ctx.run_id).await.unwrap();
    tasks.retain(|t| t.data.created_by == FOR_PAGES);
    tasks
}

#[tokio::test]
async fn a_link_to_another_part_of_the_product_is_not_dead() {
    let kit = Kit::new().await;
    let shows = Arc::new(Shows { opened: vec!["/login"], ..Shows::default() });
    let walker = Walker { ctx: kit.ctx.clone(), exec: Arc::clone(&shows) as Arc<dyn GateExec> };
    let site = Site { exec: shows.as_ref(), cancel: &kit.ctx.shutdown, worker: "w-1", dir: "d", ids: "walk" };
    let tour = |root: &str| Tour { how: json!({"root": root}).as_object().unwrap().clone(), pages: Vec::new() };
    let dead = |says: &str, to: &str| Fault { to: Some(to.into()), ..fault(says, &["/ at 375 px, light"]) };
    let mut faults = vec![dead("Sign in", "/login"), dead("Old", "/gone"), fault("pale", &["/ at 375 px, light"])];
    walker.keep_dead(&site, &[tour("site")], &mut faults).await.unwrap();
    assert!(shows.asked().is_empty(), "there is no other part");
    walker.keep_dead(&site, &[tour("site"), tour("panel")], &mut faults).await.unwrap();
    assert_eq!(shows.asked(), [json!({"root": "panel", "pages": ["/gone", "/login"], "widths": [375]})]);
    assert_eq!(faults.iter().map(|f| f.says.as_str()).collect::<Vec<_>>(), ["Old", "pale"]);
}

#[tokio::test]
async fn what_is_wrong_with_the_finished_pages_becomes_one_task_at_a_time() {
    let kit = Kit::new().await;
    let git = TestGit::new(&kit).await;
    let shows = Arc::new(Shows::default());
    let walker = Walker { ctx: kit.ctx.clone(), exec: Arc::clone(&shows) as Arc<dyn GateExec> };
    walker.go().await.unwrap();
    assert!(shows.asked().is_empty(), "nobody opened a page of this project yet");
    later(&walker).await;

    // An agent looked at five pages of its branch.
    kit.add_agent("builder-01").await;
    let input = json!({"build": "make", "root": "dist", "pages": ["/", "/a", "/b", "/c", "/d"], "widths": [800]});
    let new = NewExec {
        id: Some("builder-01.1.1.0".into()),
        worker_id: enroll_as(&kit.ctx.store, "w-1").await,
        tool: "look".into(),
        input,
        cwd: Some("agents/builder-01/T-1".into()),
        timeout_secs: 1,
        requested_by: "builder-01".into(),
    };
    kit.ctx.store.create_exec(new).await.unwrap();
    let seen = ToolOutput::ok("seen").with_metadata(json!({"looked": true}));
    kit.ctx.store.finish_exec("builder-01.1.1.0", &seen, 1).await.unwrap();

    *shows.found.lock().unwrap() =
        vec![json!({"page": "/", "at": "1440 px, light", "kind": "cut_text", "says": "The button is cut off"})];
    walker.go().await.unwrap();
    let asked = shows.asked();
    assert_eq!(asked.len(), 2, "four pages a call: {asked:?}");
    assert_eq!((&asked[0]["build"], asked[1].get("build")), (&json!("make"), None), "it is built once");
    assert_eq!(asked[1], json!({"root": "dist", "pages": ["/d"], "widths": [375, 1440]}));
    let first = tasks(&walker).await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].title, "Repair one thing a visitor sees on the finished pages");
    assert!(first[0].data.description.contains("1. The button is cut off\n   Seen on `/ at 1440 px, light`."));

    // Main did not move; then it did, but the task is still open; then too little time passed.
    later(&walker).await;
    walker.go().await.unwrap();
    git.land("src/b.rs", "b = 1\n").await;
    walker.go().await.unwrap();
    kit.ctx.store.set_task_state(&first[0].id, TaskState::Merged, None).await.unwrap();
    let text = walker.ctx.store.meta(&walker.key()).await.unwrap().unwrap();
    walker.keep(&Memory { at: now_ms(), ..serde_json::from_str(&text).unwrap() }).await.unwrap();
    walker.go().await.unwrap();
    assert!(shows.asked().is_empty());

    // The repair did not help: once more, and then never again for the same fault.
    for (n, all) in [(1, 2), (2, 2)] {
        later(&walker).await;
        git.land("src/b.rs", &format!("b = {}\n", n + 1)).await;
        walker.go().await.unwrap();
        let tasks = tasks(&walker).await;
        assert_eq!(tasks.len(), all, "after walk {n}");
        for task in tasks {
            kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
        }
    }
    shows.asked();

    // A main that cannot be shown is opened again after a while, without a new commit.
    *shows.unbuilt.lock().unwrap() = true;
    git.land("src/b.rs", "b = 9\n").await;
    for _ in 0..2 {
        later(&walker).await;
        walker.go().await.unwrap();
        assert_eq!(shows.asked().len(), 1, "the rest needs the same build");
    }
    assert_eq!(tasks(&walker).await.len(), 2);
}
