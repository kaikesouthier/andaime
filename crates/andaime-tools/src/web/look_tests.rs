use super::*;
use crate::testutil::{ctx_in, run_err};

fn check(input: Value) -> Result<Request, String> {
    serde_json::from_value::<Input>(input).map_err(|e| e.to_string())?.check()
}

#[test]
fn a_call_names_a_source_and_pages_and_gets_a_phone_and_a_desktop() {
    let r = check(json!({"build": " npm run build ", "root": "dist", "pages": ["/", "/pricing", "/"]})).unwrap();
    assert_eq!((r.build.as_deref(), &r.source), (Some("npm run build"), &Source::Folder("dist".into())));
    let views: Vec<String> = r.views.iter().map(ToString::to_string).collect();
    let light =
        ["/ at 375 px, light", "/ at 1440 px, light", "/pricing at 375 px, light", "/pricing at 1440 px, light"];
    assert_eq!(views, light);
    assert!(r.full_page && r.actions.is_empty() && r.wait_for.is_none() && r.cookies.is_empty());

    let r = check(json!({"start": "npm run dev", "port": 5173, "pages": ["/a?b=1"], "widths": [800],
            "themes": ["dark", "light"], "full_page": false, "wait_for": "#app h1", "cookies": {"session": "a=b"},
            "actions": [{"click": "#menu"}, {"key": "Tab"}]}))
    .unwrap();
    assert_eq!(r.source, Source::Command { start: "npm run dev".into(), port: 5173 });
    assert_eq!((r.views.len(), r.actions.len(), r.full_page), (2, 2, false));
    assert_eq!(r.views[0].theme, Theme::Dark);
    assert_eq!(r.cookies, [("session".to_owned(), "a=b".to_owned())]);
    let form = json!({"page": "/login", "actions": [{"type": "#mail", "text": "ana"}, {"click": "button"}]});
    let r = check(json!({"root": "dist", "pages": ["/a", "/b"], "sign_in": form})).unwrap();
    assert_eq!(r.sign_in.map(|s| (s.page, s.actions.len())), Some(("/login".to_owned(), 2)));
}

#[test]
fn what_cannot_be_shown_is_refused_with_what_to_do() {
    for (input, why) in [
        (json!({"pages": ["/"]}), "say where the pages come from"),
        (json!({"root": "dist", "start": "x", "pages": ["/"]}), "needs the port"),
        (json!({"start": "x", "pages": ["/"]}), "needs the port"),
        (json!({"root": "dist", "pages": []}), "1 to 50 pages"),
        (json!({"root": "dist", "pages": ["http://localhost:3000/"]}), "such as /pricing"),
        (json!({"root": "dist", "pages": ["//elsewhere.example/"]}), "such as /pricing"),
        (json!({"root": "dist", "pages": ["/"], "widths": [100]}), "320 to 2560"),
        (json!({"root": "dist", "pages": ["/"], "cookies": {"a=b": "c"}}), "`a=b` is not a cookie"),
        (json!({"root": "dist", "pages": ["/"], "cookies": {"a": "b; Path=/"}}), "`a` is not a cookie"),
        (json!({"root": "dist", "pages": ["/"], "themes": ["sepia"]}), "unknown variant"),
        (json!({"root": "dist", "pages": ["/"], "themes": []}), "one theme"),
        (json!({"root": "dist", "pages": ["/a", "/b"], "actions": [{"click": "a"}]}), "give them in `sign_in`"),
        (
            json!({"root": "dist", "pages": ["/"], "sign_in": {"page": "login", "actions": [{"key": "Tab"}]}}),
            "sign_in: `login`",
        ),
        (json!({"root": "dist", "pages": ["/"], "sign_in": {"page": "/login", "actions": []}}), "needs the actions"),
        (
            json!({"root": "dist", "pages": ["/"], "sign_in": {"page": "/in", "actions": [{"captcha": "auto"}]}}),
            "no captcha",
        ),
        (json!({"root": "dist", "pages": ["/"], "actions": [{"captcha": "auto"}]}), "no captcha"),
        (json!({"root": "dist", "pages": ["/"], "actions": [{"click": "a", "hover": "b"}]}), "action 1"),
        (json!({"root": "dist", "pages": ["/"], "page": "/"}), "unknown field"),
    ] {
        let e = check(input.clone()).unwrap_err();
        assert!(e.contains(why), "{input}: {e}");
    }
}

/// Each used to be an error, a hundred times a night: the agent then asked for the same in
/// another form.
#[test]
fn a_call_that_asks_for_too_much_shows_what_fits_and_names_the_rest() {
    let r = check(json!({"root": "dist", "pages": ["/a", "/b", "/c"], "themes": ["light", "dark"]})).unwrap();
    assert_eq!((r.views.len(), r.left.len()), (MAX_PICTURES, 4));
    assert!(r.left.iter().all(|v| v.path == "/c"), "whole pages first: {:?}", r.left);

    let r = check(json!({"root": "dist", "pages": [
        {"path": "/a", "viewport": "desktop"}, {"url": "/a", "viewport": "phone"}, "{\n \"path\": \"/b\"\n}",
    ]}))
    .unwrap();
    let paths = distinct(r.views.iter().map(|v| v.path.as_str()));
    assert_eq!((paths, r.views.len()), (vec!["/a", "/b"], 4), "each on a phone and a desktop");

    let both = json!({"root": "out", "start": "node server.js", "port": 3000, "pages": ["/"]});
    assert_eq!(check(both).unwrap().source, Source::Command { start: "node server.js".into(), port: 3000 });
    let r = check(json!({"root": "out", "port": 3000, "pages": ["/"]})).unwrap();
    assert_eq!((r.source, r.left.len()), (Source::Folder("out".into()), 0));
}

/// The schema names only the options most calls need, so this has to hold all of them.
#[tokio::test]
async fn every_option_is_explained_on_request() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let help = crate::testutil::run_ok("look", json!({"help": true}), &ctx).await.content;
    let spec = LookTool::new(Arc::new(Web::new(super::super::WebSettings::default()))).spec();
    for option in spec.parameters["properties"].as_object().unwrap().keys().filter(|name| *name != "help") {
        assert!(help.contains(&format!("{option}:")) || help.contains(&format!("{option} and")), "{option}");
    }
    for action in ["click", "click_ax", "type", "hover", "check", "select", "key", "scroll", "wait_ms", "wait_for"] {
        assert!(help.contains(&format!("{{\"{action}\": ")), "{action}");
    }
    let limits = [WIDTHS.start().to_string(), WIDTHS.end().to_string(), format!("at most {MAX_PAGES}")];
    assert!(limits.iter().all(|l| help.contains(l)) && help.contains(&format!("{MAX_PICTURES} pictures")));
    assert!(help.len() < 4000 && !help.contains("{ACTIONS}") && !help.contains("captcha"), "{}", help.len());
    let msg = run_err("look", json!({"root": "dist", "pages": ["/"], "actions": [{"press": "a"}]}), &ctx).await;
    assert!(msg.contains("`press`, expected one of `click`") && msg.contains("look with only"), "{msg}");
}

#[tokio::test]
async fn without_a_sandbox_there_is_no_browser() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let msg = run_err("look", json!({"root": ".", "pages": ["/"]}), &ctx).await;
    assert!(msg.contains("only in an agent's sandbox"), "{msg}");
}

#[test]
fn a_server_that_is_not_there_is_told_with_its_last_words() {
    let source = Source::Command { start: "npm start".into(), port: 3000 };
    let down = Down::Exited { code: 1, said: "Missing script: \"start\"".into() };
    let out = no_server(&source, down, Some("Run `npm ci` first.".into()));
    assert!(out.is_error && out.metadata.get("looked").is_none());
    assert!(out.content.ends_with("\n\nRun `npm ci` first."), "{}", out.content);
    assert!(out.content.contains("exit code 1") && out.content.contains("Missing script"), "{}", out.content);
    let out = no_server(&source, Down::Silent { within: server::QUIET, said: String::new() }, None);
    assert!(out.content.contains("within 90 s") && out.content.contains("printed nothing"), "{}", out.content);
}

#[test]
fn the_calls_own_limits_end_it_before_the_controller_does() {
    assert!(BUILD + server::QUIET + CLOSING * 2 < CALL && CALL < Duration::from_secs(420));
}
