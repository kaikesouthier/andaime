//! `look` in a sandbox: it starts the project, sees its pages and leaves nothing running.

use crate::world::{World, enabled, processes, proxied, sandbox};
use andaime_core::ToolOutput;
use andaime_proto::Sandbox;
use andaime_worker::executor::{Call, Start};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

fn viewer(agent: &str) -> Sandbox {
    Sandbox { cpus: 2.0, memory_mb: 2048, pids: 512, ..sandbox(agent) }
}

/// The pages `look`'s driver is tested on, written into the task folder of agent `a`.
fn site(w: &World) {
    let dir = w.path("ws/agents/a/T-1/site");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in [
        ("index.html", include_str!("../../../andaime-web/tests/pages/good.html")),
        ("good.css", include_str!("../../../andaime-web/tests/pages/good.css")),
        ("icon.svg", include_str!("../../../andaime-web/tests/pages/icon.svg")),
        ("good.html", include_str!("../../../andaime-web/tests/pages/good.html")),
        ("traps.html", include_str!("../../../andaime-web/tests/pages/traps.html")),
        ("bad.html", include_str!("../../../andaime-web/tests/pages/bad.html")),
        ("tall.html", include_str!("../../../andaime-web/tests/pages/tall.html")),
    ] {
        std::fs::write(dir.join(name), text).unwrap();
    }
}

/// A `look` call of agent `a` in its task folder. Its pictures go to `ANDAIME_TEST_PICTURES`, for
/// people to look at.
async fn look(w: &World, sandbox: Sandbox, input: Value) -> ToolOutput {
    let started = std::time::Instant::now();
    let call = Call {
        cwd: Some("agents/a/T-1".to_owned()),
        timeout: Duration::from_secs(420),
        ..w.call(sandbox, "look", input)
    };
    let name = call.exec_id.clone();
    let out = w.run(call, None).await;
    println!("\n{name} took {:?}\n{}\n{}", started.elapsed(), out.content, out.metadata);
    for (n, picture) in out.images.iter().enumerate() {
        println!("{name}-{n}: {}, {} KB", picture.label, picture.data_base64.len() * 3 / 4 / 1024);
        assert!(picture.mime == "image/jpeg" && picture.data_base64.starts_with("/9j/"), "{}", picture.label);
        if let Some(dir) = std::env::var_os("ANDAIME_TEST_PICTURES") {
            std::fs::write(Path::new(&dir).join(format!("{}-{name}-{n}.b64", w.worker)), &picture.data_base64).unwrap();
        }
    }
    out
}

/// Asserts that neither a server nor a browser of a `look` call is left in `agent`'s container.
async fn nothing_runs(w: &World, agent: &str) {
    let names = w.sh(agent, "cat /proc/[0-9]*/comm 2>/dev/null | sort -u").await;
    let left = names.lines().find(|name| ["chrom", "python", "Xvfb", "http"].iter().any(|p| name.contains(p)));
    assert_eq!(left, None, "still running: {names}");
}

#[tokio::test]
async fn look_shows_a_good_page_on_a_phone_and_a_desktop_by_day_and_night() {
    if !enabled("look_shows_a_good_page_on_a_phone_and_a_desktop_by_day_and_night") {
        return;
    }
    let w = World::new();
    site(&w);
    let input = json!({"build": "cp -r site dist", "root": "dist", "pages": ["/"], "themes": ["light", "dark"]});
    let out = look(&w, viewer("a"), input).await;
    assert!(!out.is_error && out.metadata["looked"] == true, "{}", out.content);
    assert_eq!((out.images.len(), &out.metadata["problems"]), (4, &json!({})), "{}", out.content);
    assert_eq!(out.content.matches("No problem measured").count(), 4);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn look_tells_what_is_wrong_with_a_bad_page_and_cuts_a_tall_one() {
    if !enabled("look_tells_what_is_wrong_with_a_bad_page_and_cuts_a_tall_one") {
        return;
    }
    let w = World::new();
    site(&w);
    let out = look(&w, viewer("a"), json!({"root": "site", "pages": ["/bad", "/tall"]})).await;
    assert!(!out.is_error && out.metadata["looked"] == true, "{}", out.content);
    let problems = out.metadata["problems"].as_object().unwrap();
    for kind in ["sideways_scroll", "low_contrast", "broken_image", "broken_link", "unstyled", "console_error"] {
        assert!(problems.contains_key(kind), "{kind}: {problems:?}");
    }
    assert!(out.images[2].label.contains("cut at 6000 of"), "{}", out.images[2].label);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn look_starts_the_projects_own_server_and_acts_on_its_page() {
    if !enabled("look_starts_the_projects_own_server_and_acts_on_its_page") {
        return;
    }
    let w = World::new();
    site(&w);
    let out = look(
        &w,
        viewer("a"),
        json!({"start": "cd site && python3 -m http.server $PORT --bind 127.0.0.1", "port": 4173, "pages": ["/bad.html"],
               "widths": [375], "full_page": false, "actions": [{"hover": "nav a"}, {"key": "Tab"}]}),
    )
    .await;
    assert!(!out.is_error && out.content.contains("HTTP 200"), "{}", out.content);
    assert_eq!(out.images.len(), 1);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn look_says_what_a_failed_build_or_a_failed_server_printed() {
    if !enabled("look_says_what_a_failed_build_or_a_failed_server_printed") {
        return;
    }
    let w = World::new();
    site(&w);
    let input = json!({"build": "echo cannot find module left-pad; exit 2", "root": "site", "pages": ["/"]});
    let out = look(&w, viewer("a"), input).await;
    assert!(out.is_error && out.content.contains("left-pad") && out.images.is_empty(), "{}", out.content);
    assert_eq!((out.metadata.get("looked"), &out.metadata["stopped"]), (None, &json!("build")));

    let out =
        look(&w, viewer("a"), json!({"start": "echo no such script; exit 1", "port": 4174, "pages": ["/"]})).await;
    assert!(out.is_error && out.content.contains("no such script") && out.metadata["stopped"] == "server");

    let silent = json!({"start": "echo thinking; sleep 600", "port": 4175, "pages": ["/"]});
    let started = std::time::Instant::now();
    let out = look(&w, viewer("a"), silent).await;
    assert!(out.is_error && out.content.contains("within 90 s") && out.content.contains("thinking"), "{}", out.content);
    assert!(started.elapsed() < Duration::from_secs(110), "{:?}", started.elapsed());
    assert_eq!(processes(&w, "a", "sleep 600").await, 0);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn a_cancelled_look_leaves_nothing_running() {
    if !enabled("a_cancelled_look_leaves_nothing_running") {
        return;
    }
    let w = World::new();
    site(&w);
    let input = json!({"root": "site", "pages": ["/", "/tall"], "wait_for": "#never"});
    let call = Call { cwd: Some("agents/a/T-1".to_owned()), ..w.call(viewer("a"), "look", input) };
    let Ok(Start::New(cancel)) = w.ex.begin(&call.exec_id) else { panic!("not new") };
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        stop.cancel();
    });
    let out = w.ex.run(call, cancel, None).await.0;
    assert!(out.is_error && out.images.is_empty(), "{}", out.content);
    nothing_runs(&w, "a").await;
}

#[tokio::test]
async fn look_reaches_the_projects_page_past_the_worker_s_proxy() {
    if !enabled("look_reaches_the_projects_page_past_the_worker_s_proxy") {
        return;
    }
    let w = World::new();
    site(&w);
    let sandbox = Sandbox { cpus: 2.0, memory_mb: 2048, pids: 512, ..proxied("a", "look", &["example.org"]) };
    let out = look(&w, sandbox, json!({"root": "site", "pages": ["/"], "widths": [1440]})).await;
    assert!(!out.is_error && out.metadata["problems"] == json!({}), "{}", out.content);
}

/// Copies the folder `from` to `to`, links left out.
fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let (kind, target) = (entry.file_type().unwrap(), to.join(entry.file_name()));
        if kind.is_dir() {
            copy_folder(&entry.path(), &target);
        } else if kind.is_file() {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// `look` by hand on a project of your own: `ANDAIME_LOOK_PROJECT` is its folder and
/// `ANDAIME_LOOK_INPUT` the call's input as JSON; what was seen is printed.
#[tokio::test]
async fn look_shows_the_project_you_name() {
    let asked = (std::env::var("ANDAIME_LOOK_PROJECT"), std::env::var("ANDAIME_LOOK_INPUT"));
    let (true, (Ok(project), Ok(input))) = (enabled("look_shows_the_project_you_name"), asked) else { return };
    let w = World::new();
    copy_folder(Path::new(&project), &w.path("ws/agents/a/T-1"));
    let out = look(&w, viewer("a"), serde_json::from_str(&input).unwrap()).await;
    assert!(!out.is_error, "{}", out.content);
    nothing_runs(&w, "a").await;
}
