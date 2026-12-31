use super::report::{MAX_AX_TEXT, MAX_REPORT_TEXT, ax_report, page_report};
use super::*;
use andaime_core::Picture;
use andaime_web::block;
use andaime_web::browse::{Action, CaptchaMethod, Outcome};

fn action(v: Value) -> Result<Action, String> {
    serde_json::from_value::<ActionInput>(v).map_err(|e| e.to_string())?.action(1)
}

#[test]
fn actions_are_read_strictly() {
    assert_eq!(action(json!({"click": " #more "})), Ok(Action::Click("#more".into())));
    assert_eq!(action(json!({"click": "e12"})), Ok(Action::Click("e12".into())));
    assert_eq!(
        action(json!({"click_ax": {"role": " button ", "name": " Sign in "}})),
        Ok(Action::ClickAx { role: "button".into(), name: "Sign in".into() })
    );
    assert!(action(json!({"click_ax": {"role": "button"}})).unwrap_err().contains("missing field"));
    assert!(action(json!({"click_ax": {"role": "button", "name": " "}})).unwrap_err().contains("needs a name"));
    assert_eq!(
        action(json!({"type": "#q", "text": "vps", "submit": true})),
        Ok(Action::Type { selector: "#q".into(), text: "vps".into(), submit: true })
    );
    assert_eq!(action(json!({"hover": "#go"})), Ok(Action::Hover("#go".into())));
    assert_eq!(action(json!({"check": "#agree"})), Ok(Action::Check { target: "#agree".into(), checked: true }));
    assert_eq!(
        action(json!({"check": "e3", "checked": false})),
        Ok(Action::Check { target: "e3".into(), checked: false })
    );
    assert_eq!(
        action(json!({"select": "#choice", "value": "b"})),
        Ok(Action::Select { target: "#choice".into(), value: Some("b".into()), label: None })
    );
    assert_eq!(
        action(json!({"select": "#choice", "label": " Beta "})),
        Ok(Action::Select { target: "#choice".into(), value: None, label: Some("Beta".into()) })
    );
    assert_eq!(action(json!({"key": "Enter"})), Ok(Action::Key("Enter".into())));
    assert_eq!(action(json!({"scroll": "bottom"})), Ok(Action::Scroll { to_bottom: true }));
    assert_eq!(action(json!({"wait_ms": 99_999})), Ok(Action::Wait(driver::MAX_WAIT)));
    assert_eq!(action(json!({"wait_for": ".x"})), Ok(Action::WaitFor(".x".into())));
    assert_eq!(action(json!({"captcha": "auto"})), Ok(Action::Captcha(CaptchaMethod::Auto)));
    assert_eq!(action(json!({"captcha": "solve"})), Ok(Action::Captcha(CaptchaMethod::Solve)));
    assert!(action(json!({"captcha": "click"})).unwrap_err().contains("\"auto\" or \"solve\""));
    assert!(action(json!({"click": "a", "scroll": "down"})).unwrap_err().contains("exactly one"));
    assert!(action(json!({})).unwrap_err().contains("exactly one"));
    assert!(action(json!({"type": "#q"})).unwrap_err().contains("needs text"));
    assert!(action(json!({"click": "a", "text": "x"})).unwrap_err().contains("go with type"));
    assert!(action(json!({"check": "#agree", "checked": true, "scroll": "down"})).unwrap_err().contains("exactly one"));
    assert!(action(json!({"hover": "#go", "checked": true})).unwrap_err().contains("checked goes with check"));
    assert!(action(json!({"select": "#choice"})).unwrap_err().contains("needs value or label"));
    assert!(action(json!({"click": "#go", "value": "b"})).unwrap_err().contains("value and label go with select"));
    assert!(action(json!({"scroll": "up"})).unwrap_err().contains("\"down\" or \"bottom\""));
    assert!(action(json!({"click": ""})).unwrap_err().contains("1 to 500"));
    assert!(action(json!({"drag": "a"})).unwrap_err().contains("unknown field"));
}

#[test]
fn the_helper_starts_a_real_browser_with_the_webdriver_flag_off() {
    assert!(HELPER.contains("--remote-debugging-pipe") && HELPER.contains("3<&0 4>&1"));
    assert!(HELPER.contains("--disable-blink-features=AutomationControlled"));
    assert!(HELPER.contains("--enable-unsafe-swiftshader"));
    assert!(HELPER.contains("--use-gl=angle") && HELPER.contains("--use-angle=swiftshader"));
    assert!(HELPER.contains("--headless=new") && HELPER.contains("Xvfb"));
    for never in ["--enable-automation", "--user-agent", "webdriver", "--remote-debugging-port", "stealth", "navigator"]
    {
        assert!(!HELPER.contains(never), "{never}");
    }
}

#[tokio::test]
async fn a_pages_requests_are_held_to_the_url_rules_without_the_page_turn() {
    let web = Web::new(crate::web::WebSettings::default());
    let mut gate = WebGate { web: &web };
    for (raw, needle) in [
        ("http://127.0.0.1:7300/", "local or private address"),
        ("http://169.254.169.254/latest/meta-data/", "local or private address"),
        ("http://localhost/", "local or private address"),
        ("http://10.1.2.3/", "local or private address"),
        ("file:///etc/passwd", "only http and https"),
        ("http://user:pw@example.org/", "user name or password"),
    ] {
        let err = gate.admit_resource(&Url::parse(raw).unwrap()).await.unwrap_err();
        assert!(err.contains(needle), "{raw}: {err}");
    }
    assert!(gate.admit_resource(&Url::parse("https://93.184.216.34/").unwrap()).await.is_ok());
    // Tests may allow private addresses, as for the pages themselves.
    let open = Web::new(crate::web::WebSettings { allow_private: true, ..crate::web::WebSettings::default() });
    let mut gate = WebGate { web: &open };
    assert!(gate.admit_resource(&Url::parse("http://127.0.0.1:7300/").unwrap()).await.is_ok());
}

#[tokio::test]
async fn an_unsolved_captcha_block_does_not_forbid_solving_and_a_solved_one_is_not_a_block() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = crate::testutil::ctx_in(dir.path(), &[]);
    let plan = Plan {
        url: Url::parse("https://example.org/").unwrap(),
        wait_for: None,
        actions: Vec::new(),
        screenshot: false,
        load_timeout: Duration::from_secs(5),
        captcha: CaptchaOptions::default(),
        proxy_auth: None,
        ax: false,
    };
    let outcome = |captcha: Value| Outcome {
        browser: "Chrome/131".into(),
        url: "https://example.org/".into(),
        title: "Just a moment...".into(),
        html: include_str!("../../../andaime-web/tests/fixtures/cloudflare-challenge.html").into(),
        status: Some(403),
        headers: vec![("cf-mitigated".into(), "challenge".into())],
        screenshot: None,
        notes: Vec::new(),
        refused: None,
        captcha: Some(captcha),
        ..Outcome::default()
    };
    let out = respond(
        &plan,
        &Part::default(),
        outcome(json!({"kind": "cloudflare_challenge", "state": "waiting", "method": "auto"})),
        &ctx,
        Instant::now(),
    )
    .await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.starts_with(block::BLOCKED), "{}", out.content);
    assert!(out.content.contains("free attempt is all there is"), "{}", out.content);
    assert_eq!(out.metadata["blocked"], "challenge");
    assert_eq!(out.metadata["captcha"]["kind"], "cloudflare_challenge");
    // Once a captcha passed, the old challenge's status and marks are not a block.
    let out = respond(
        &plan,
        &Part::default(),
        outcome(json!({"kind": "cloudflare_challenge", "state": "passed", "method": "auto"})),
        &ctx,
        Instant::now(),
    )
    .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.metadata.get("blocked").is_none());
}

#[tokio::test]
async fn ax_snapshots_page_errors_and_screenshot_metadata_are_in_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = crate::testutil::ctx_in(dir.path(), &[]);
    let plan = Plan {
        url: Url::parse("https://example.org/").unwrap(),
        wait_for: None,
        actions: Vec::new(),
        screenshot: true,
        load_timeout: Duration::from_secs(5),
        captcha: CaptchaOptions::default(),
        proxy_auth: None,
        ax: true,
    };
    let outcome = Outcome {
        browser: "Chrome/131".into(),
        url: "https://example.org/".into(),
        title: "Example".into(),
        html: "<html><body><h1>Hello</h1><a href='/docs'>Docs</a></body></html>".into(),
        status: Some(200),
        headers: vec![("Content-Type".into(), "text/html".into())],
        screenshot: Some(b"\x89PNG\r\n\x1a\nfake".to_vec()),
        picture: Some("/9j/AA".into()),
        notes: vec!["clicked `#go`".into()],
        refused: None,
        captcha: None,
        ax: vec![
            driver::AxNode {
                id: "e1".into(),
                role: "heading".into(),
                name: "Hello".into(),
                value: None,
                properties: vec!["level=1".into()],
                backend_id: Some(10),
            },
            driver::AxNode {
                id: "e2".into(),
                role: "link".into(),
                name: "Docs \"v2\"".into(),
                value: Some("/docs".into()),
                properties: vec!["focused".into()],
                backend_id: Some(11),
            },
        ],
        ax_truncated: false,
        console_errors: vec!["TypeError: boom (https://example.org/app.js:3)".into()],
        failed_requests: vec!["GET https://example.org/missing: net::ERR_FAILED".into()],
        console_error_count: 1,
        failed_request_count: 1,
    };
    let out = respond(&plan, &Part::default(), outcome, &ctx, Instant::now()).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("Accessibility tree:\n"), "{}", out.content);
    assert!(out.content.contains("e1 heading \"Hello\" level=1"), "{}", out.content);
    assert!(out.content.contains("e2 link \"Docs \\\"v2\\\"\" value=\"/docs\" focused"), "{}", out.content);
    assert!(out.content.contains("Console errors:\n- TypeError: boom"), "{}", out.content);
    assert!(out.content.contains("Failed requests:\n- GET https://example.org/missing"), "{}", out.content);
    assert_eq!(out.metadata["ax_nodes"], 2);
    assert_eq!(out.metadata["ax_truncated"], false);
    assert_eq!(out.metadata["console_errors"], 1);
    assert_eq!(out.metadata["failed_requests"], 1);
    assert_eq!(out.metadata["screenshot_mime"], "image/png");
    assert_eq!(out.metadata["screenshot_bytes"], 12);
    let path = out.metadata["screenshot"].as_str().unwrap();
    assert!(std::path::Path::new(path).exists(), "screenshot saved at {path}");
    assert!(out.metadata["screenshot_path"].as_str().unwrap().contains("screenshots/"));
    assert!(out.content.contains("Screenshot: screenshots/"), "{}", out.content);
    assert_eq!(out.images, [Picture::new("https://example.org/", "image/jpeg", "/9j/AA")]);
}

#[test]
fn report_sections_are_bounded() {
    let outcome = Outcome {
        ax: (0..300)
            .map(|i| driver::AxNode {
                id: format!("e{i}"),
                role: "link".into(),
                name: "x".repeat(80),
                value: None,
                properties: Vec::new(),
                backend_id: None,
            })
            .collect(),
        ax_truncated: true,
        console_errors: vec!["e".repeat(400); 10],
        console_error_count: 25,
        failed_requests: vec!["f".repeat(400); 10],
        failed_request_count: 12,
        ..Outcome::default()
    };
    let ax = ax_report(&outcome);
    assert!(ax.len() <= MAX_AX_TEXT + 40, "{}", ax.len());
    assert!(ax.contains("accessibility tree cut at 200 nodes") || ax.contains("section cut to fit"), "{ax}");
    let report = page_report(&outcome);
    assert!(report.len() <= MAX_REPORT_TEXT + 40, "{}", report.len());
    assert!(report.contains("... and 15 more") || report.contains("section cut to fit"), "{report}");
    assert!(ax_report(&Outcome::default()).is_empty());
    assert!(page_report(&Outcome::default()).is_empty());
}
