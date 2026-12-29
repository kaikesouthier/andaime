use super::*;
use serde_json::json;

#[allow(clippy::needless_pass_by_value)]
fn el(name: &str, backend: i64, attrs: &[&str], children: Vec<Value>) -> Value {
    json!({"nodeName": name, "backendNodeId": backend, "attributes": attrs, "children": children})
}

fn page(body: Vec<Value>, title: &str) -> Value {
    json!({"nodeName": "#document", "backendNodeId": 1, "children": [
        el("HTML", 2, &[], vec![
            el("HEAD", 3, &[], vec![json!({"nodeName": "TITLE", "backendNodeId": 4, "children": [{"nodeName": "#text", "backendNodeId": 5, "nodeValue": title}]})]),
            el("BODY", 6, &[], body),
        ])
    ]})
}

#[test]
fn turnstile_in_a_closed_shadow_root() {
    let widget = json!({"nodeName": "DIV", "backendNodeId": 10, "attributes": ["class", "cf-turnstile", "data-sitekey", "0x4AAAAAAABkMYinukE8nzY", "data-callback", "onOk"],
            "shadowRoots": [{"nodeName": "#document-fragment", "backendNodeId": 11, "shadowRootType": "closed", "children": [
                el("IFRAME", 12, &["src", "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/turnstile/if/ov2/av0/rcv/abc/0x4AAAAAAABkMYinukE8nzY/light/fbE/new/normal/auto/"], vec![])
            ]}],
            "children": [el("INPUT", 13, &["type", "hidden", "name", "cf-turnstile-response", "id", "cf-chl-widget-x_response"], vec![])]});
    let d = detect(&page(vec![widget], "Sign up"));
    assert_eq!(d.kind, Some(Kind::Turnstile));
    assert_eq!(d.site_key.as_deref(), Some("0x4AAAAAAABkMYinukE8nzY"));
    assert_eq!(d.widget.as_ref().map(|w| w.backend), Some(12));
    assert_eq!((d.callback.as_deref(), d.passed), (Some("onOk"), false));
    assert_eq!(d.turnstile_inputs, vec![13]);
    assert!(d.describe().contains("Cloudflare Turnstile") && d.describe().contains("waiting"));
    // A token in the field: passed.
    let widget = el(
        "DIV",
        10,
        &["class", "cf-turnstile", "data-sitekey", "1x00000000000000000000AA"],
        vec![el("INPUT", 13, &["name", "cf-turnstile-response", "value", "XXXX.DUMMY.TOKEN.XXXX.0123456789"], vec![])],
    );
    let d = detect(&page(vec![widget], "x"));
    assert!(d.passed && d.kind == Some(Kind::Turnstile) && d.widget.is_none());
}

#[test]
fn the_widgets_checkbox_is_clicked_where_it_is_drawn() {
    // A widget whose box the page's DOM exposes: its centre is the target, wherever it sits.
    let widget = el(
        "DIV",
        10,
        &["class", "cf-turnstile", "data-sitekey", "0x4AAAAAAABkMYinukE8nzY"],
        vec![
            el(
                "IFRAME",
                11,
                &["src", "https://challenges.cloudflare.com/turnstile/if/abc/0x4AAAAAAABkMYinukE8nzY/light/normal/x"],
                vec![],
            ),
            json!({"nodeName": "#document-fragment", "backendNodeId": 12, "shadowRootType": "open", "children": [
                el("INPUT", 14, &["type", "checkbox", "aria-label", "Verify you are human"], vec![])
            ]}),
        ],
    );
    let d = detect(&page(vec![widget], "Sign up"));
    assert_eq!((d.kind, d.checkbox, d.widget.as_ref().map(|w| w.backend)), (Some(Kind::Turnstile), Some(14), Some(11)));
    // Its box too.
    let widget = el(
        "DIV",
        20,
        &["class", "h-captcha", "data-sitekey", "10000000-ffff-ffff-ffff-000000000001"],
        vec![
            el(
                "IFRAME",
                21,
                &["src", "https://newassets.hcaptcha.com/captcha/v1/x/static/hcaptcha.html#frame=checkbox"],
                vec![],
            ),
            el("DIV", 22, &["role", "checkbox", "aria-label", "I am human"], vec![]),
        ],
    );
    assert_eq!(detect(&page(vec![widget], "x")).checkbox, Some(22));
    // A page's own checkbox ("Remember me"), before the widget: never clicked in its place.
    let widget = el(
        "DIV",
        20,
        &["class", "cf-turnstile", "data-sitekey", "0x4AAAAAAABkMYinukE8nzY"],
        vec![
            el("INPUT", 23, &["type", "checkbox", "name", "remember"], vec![]),
            el("IFRAME", 21, &["src", "https://challenges.cloudflare.com/turnstile/if/x"], vec![]),
        ],
    );
    assert_eq!(detect(&page(vec![widget], "Sign in")).checkbox, None);
    // A widget drawn entirely in a closed shadow root: no element to centre, the frame's edge
    // is the fallback.
    let widget = json!({"nodeName": "DIV", "backendNodeId": 30, "attributes": ["class", "cf-turnstile", "data-sitekey", "0x4AAAAAAABkMYinukE8nzY"],
            "shadowRoots": [{"nodeName": "#document-fragment", "backendNodeId": 31, "shadowRootType": "closed", "children": [
                el("IFRAME", 32, &["src", "https://challenges.cloudflare.com/turnstile/if/abc/0x4AAAAAAABkMYinukE8nzY/light/normal/x"], vec![])
            ]}], "children": [el("INPUT", 33, &["type", "hidden", "name", "cf-turnstile-response"], vec![])]});
    let d = detect(&page(vec![widget], "x"));
    assert_eq!((d.checkbox, d.widget.as_ref().map(|w| w.backend)), (None, Some(32)));
}

#[test]
fn the_just_a_moment_page() {
    let body = vec![
        el(
            "SCRIPT",
            20,
            &[],
            vec![json!({"nodeName": "#text", "backendNodeId": 21, "nodeValue": "window._cf_chl_opt={cvId:'3'}"})],
        ),
        el(
            "DIV",
            22,
            &[],
            vec![el(
                "IFRAME",
                23,
                &[
                    "src",
                    "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/g/turnstile/if/ov2/av0/rcv0/0/xyz/0x4AAAAAAADnPIDROrmt1Wwj/light/normal",
                ],
                vec![],
            )],
        ),
        el("SCRIPT", 24, &["src", "/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1?ray=1"], vec![]),
    ];
    let d = detect(&page(body, "Just a moment..."));
    assert_eq!(d.kind, Some(Kind::CloudflareChallenge));
    assert_eq!(d.site_key.as_deref(), Some("0x4AAAAAAADnPIDROrmt1Wwj"));
}

#[test]
fn recaptcha_v2_v3_and_hcaptcha() {
    let anchor = el(
        "IFRAME",
        30,
        &[
            "src",
            "https://www.google.com/recaptcha/api2/anchor?ar=1&k=6LeIxAcTAAAAAJcZVRqyHh71UMIEGNQ_MXjiZKhI&co=x&size=normal",
        ],
        vec![],
    );
    let bframe = el("IFRAME", 31, &["src", "https://www.google.com/recaptcha/api2/bframe?hl=en&k=6LeIx"], vec![]);
    let d = detect(&page(
        vec![
            el(
                "DIV",
                29,
                &[
                    "class",
                    "g-recaptcha",
                    "data-sitekey",
                    "6LeIxAcTAAAAAJcZVRqyHh71UMIEGNQ_MXjiZKhI",
                    "data-callback",
                    "done",
                ],
                vec![anchor],
            ),
            bframe,
        ],
        "Form",
    ));
    assert_eq!(d.kind, Some(Kind::RecaptchaV2 { invisible: false, enterprise: false }));
    assert_eq!(d.site_key.as_deref(), Some("6LeIxAcTAAAAAJcZVRqyHh71UMIEGNQ_MXjiZKhI"));
    assert_eq!((d.callback.as_deref(), d.challenge.as_ref().map(|c| c.backend)), (Some("done"), Some(31)));
    let d = detect(&page(
        vec![
            el("SCRIPT", 40, &["src", "https://www.google.com/recaptcha/api.js?render=6Lc_v3KEY"], vec![]),
            el(
                "IFRAME",
                41,
                &["src", "https://www.google.com/recaptcha/api2/anchor?k=6Lc_v3KEY&size=invisible"],
                vec![],
            ),
        ],
        "x",
    ));
    assert_eq!((d.kind, d.site_key.as_deref()), (Some(Kind::RecaptchaV3 { enterprise: false }), Some("6Lc_v3KEY")));
    // A v3 container carries the action, callback and preferred site key too.
    let d = detect(&page(
        vec![
            el("SCRIPT", 40, &["src", "https://www.google.com/recaptcha/api.js?render=6Lc_v3KEY"], vec![]),
            el(
                "DIV",
                42,
                &[
                    "class",
                    "g-recaptcha",
                    "data-sitekey",
                    "6Lc_containerKEY",
                    "data-action",
                    "login",
                    "data-callback",
                    "onV3",
                ],
                vec![],
            ),
        ],
        "x",
    ));
    assert_eq!(
        (d.kind, d.site_key.as_deref(), d.action.as_deref(), d.callback.as_deref()),
        (Some(Kind::RecaptchaV3 { enterprise: false }), Some("6Lc_containerKEY"), Some("login"), Some("onV3"))
    );
    let d = detect(&page(
        vec![el(
            "IFRAME",
            50,
            &[
                "src",
                "https://newassets.hcaptcha.com/captcha/v1/abc/static/hcaptcha.html#frame=checkbox&id=0&sitekey=10000000-ffff-ffff-ffff-000000000001",
            ],
            vec![],
        )],
        "x",
    ));
    assert_eq!((d.kind, d.site_key.as_deref()), (Some(Kind::HCaptcha), Some("10000000-ffff-ffff-ffff-000000000001")));
    assert!(!detect(&page(vec![el("P", 60, &[], vec![])], "Hello")).found());
}

#[test]
fn scripts_carry_their_arguments_as_json() {
    let js = inject_js("tok\"en", Kind::Turnstile, Some("window.onOk"));
    assert!(js.contains(r#"["tok\"en","turnstile","window.onOk"]"#), "{js}");
    assert!(inject_js("t", Kind::RecaptchaV3 { enterprise: false }, None).contains("recaptcha_v3"));
    // The site key is shortened in messages.
    let d = Detected {
        kind: Some(Kind::Turnstile),
        site_key: Some("0x4AAAAAAABkMYinukE8nzY".to_owned()),
        ..Detected::default()
    };
    assert!(d.describe().contains("0x4AAAAAAABkMY…"), "{}", d.describe());
}
