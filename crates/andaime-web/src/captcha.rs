//! Finding captchas on a page, telling whether they passed, and the page script that hands a
//! solved token to the page.
//!
//! Detection reads the DOM through the DevTools protocol with shadow roots pierced (Turnstile
//! draws its iframe inside a closed shadow root no page script can open): the widgets' iframes
//! (`challenges.cloudflare.com`, `google.com/recaptcha/…/anchor`, `hcaptcha.com …frame=checkbox`),
//! their `data-sitekey` containers, their response fields, and the marks of the Cloudflare
//! "Just a moment" page. Pure: the caller fetches the document.
//!
//! Adapted from Codado's `crates/codado-tools/src/browser/captcha.rs` (MIT, same author), cut down
//! to what Andaime needs: no hand-off bar or take-over, no key-shortening helper.

use serde_json::Value;

/// What kind of captcha is on the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    RecaptchaV2 {
        invisible: bool,
        enterprise: bool,
    },
    RecaptchaV3 {
        enterprise: bool,
    },
    Turnstile,
    /// The Cloudflare "Just a moment" interstitial (a Turnstile in challenge mode), which no
    /// solving service is sent; only the free attempt and another source.
    CloudflareChallenge,
    HCaptcha,
}

impl Kind {
    /// A short label for the model.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::RecaptchaV2 { enterprise: true, .. } => "reCAPTCHA Enterprise",
            Self::RecaptchaV2 { invisible: true, .. } => "invisible reCAPTCHA v2",
            Self::RecaptchaV2 { .. } => "reCAPTCHA v2",
            Self::RecaptchaV3 { enterprise: true } => "reCAPTCHA v3 Enterprise",
            Self::RecaptchaV3 { .. } => "reCAPTCHA v3",
            Self::Turnstile => "Cloudflare Turnstile",
            Self::CloudflareChallenge => "Cloudflare \"Just a moment\" check",
            Self::HCaptcha => "hCaptcha",
        }
    }

    /// The `captcha.kind` value in metadata.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::RecaptchaV2 { .. } => "recaptcha_v2",
            Self::RecaptchaV3 { .. } => "recaptcha_v3",
            Self::Turnstile => "turnstile",
            Self::CloudflareChallenge => "cloudflare_challenge",
            Self::HCaptcha => "hcaptcha",
        }
    }
}

/// A widget's iframe on the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub backend: i64,
    pub src: String,
}

/// What is on the page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detected {
    pub kind: Option<Kind>,
    pub site_key: Option<String>,
    /// The widget's own iframe (its checkbox), when it has one.
    pub widget: Option<Frame>,
    /// A challenge iframe (reCAPTCHA's image grid, hCaptcha's puzzle), when present.
    pub challenge: Option<Frame>,
    /// A response field already holds a token.
    pub passed: bool,
    /// `data-action` of the widget.
    pub action: Option<String>,
    /// `data-callback` of the widget (a global function name).
    pub callback: Option<String>,
    /// `backendNodeId`s of Turnstile response inputs (filled through the protocol: they may sit
    /// in a closed shadow root).
    pub turnstile_inputs: Vec<i64>,
    /// The widget's own checkbox (a `checkbox` input or a `role="checkbox"` element that names
    /// itself as the check), when the page's DOM exposes it. A widget that exposes one can be
    /// clicked rather than solved; `None` when it draws its box where the page's DOM cannot see it
    /// (a cross-origin frame), which is why the click itself goes through the accessibility tree.
    pub checkbox: Option<i64>,
}

impl Detected {
    /// Whether any captcha was found.
    #[must_use]
    pub fn found(&self) -> bool {
        self.kind.is_some()
    }

    /// One line for the model.
    #[must_use]
    pub fn describe(&self) -> String {
        let Some(kind) = self.kind else { return "No captcha found on the page.".to_owned() };
        let mut s = format!("Captcha on this page: {}", kind.label());
        if let Some(k) = &self.site_key {
            s.push_str(&format!(", site key {}", short_key(k)));
        }
        s.push_str(if self.passed {
            " — passed."
        } else if self.challenge.is_some() {
            " — a challenge (images or puzzle) is open."
        } else {
            " — waiting."
        });
        s
    }
}

/// `key` for a message, cut at `max` characters with an ellipsis.
fn short_key(key: &str) -> String {
    if key.chars().count() > 14 { format!("{}…", key.chars().take(14).collect::<String>()) } else { key.to_owned() }
}

fn attrs(n: &Value) -> Vec<(&str, &str)> {
    n.get("attributes")
        .and_then(Value::as_array)
        .map(|a| a.chunks(2).filter_map(|p| Some((p.first()?.as_str()?, p.get(1)?.as_str()?))).collect())
        .unwrap_or_default()
}

fn attr<'a>(n: &'a Value, name: &str) -> Option<&'a str> {
    n.get("attributes")?
        .as_array()?
        .chunks(2)
        .find(|p| p.first().and_then(Value::as_str) == Some(name))?
        .get(1)?
        .as_str()
}

/// Whether a checkbox says it is the browser check's own ("Verify you are human", "I'm not a
/// robot", a Turnstile or reCAPTCHA box): a page's own box ("Remember me") says nothing of the
/// kind, and is never clicked in its place.
fn names_the_check(n: &Value) -> bool {
    let words = ["verify", "human", "robot", "captcha", "turnstile", "recaptcha", "challenge"];
    ["aria-label", "title", "name", "id", "class"].iter().any(|k| {
        attr(n, k).is_some_and(|v| {
            let v = v.to_ascii_lowercase();
            words.iter().any(|w| v.contains(w))
        })
    })
}

/// The titles Cloudflare's interstitial ("Just a moment…", "Attention Required!") shows.
fn is_moment(title: &str) -> bool {
    let t = title.trim().to_lowercase();
    t.starts_with("just a moment") || t.starts_with("attention required")
}

fn turnstile_key(s: &str) -> Option<String> {
    s.split(['/', '?', '&', '=', '#'])
        .find(|seg| {
            let b = seg.as_bytes();
            b.len() >= 18
                && b.get(1) == Some(&b'x')
                && b.first().is_some_and(|c| (b'0'..=b'3').contains(c))
                && b.get(2..)
                    .is_some_and(|rest| rest.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-'))
        })
        .map(str::to_owned)
}

fn query_param(src: &str, name: &str) -> Option<String> {
    let q = src.split_once('?').map_or("", |(_, q)| q);
    let q = q.replace('#', "&");
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
        .filter(|v| !v.is_empty())
}

fn hash_param(src: &str, name: &str) -> Option<String> {
    let h = src.split_once('#').map(|(_, h)| h)?;
    h.split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
        .filter(|v| !v.is_empty())
}

/// An element with a `data-sitekey` (a widget's container).
#[derive(Clone)]
struct KeyedWidget {
    class: String,
    key: String,
    action: Option<String>,
    callback: Option<String>,
    size: Option<String>,
}

/// Reads a document from `DOM.getDocument {depth: -1, pierce: true}`.
#[must_use]
pub fn detect(doc: &Value) -> Detected {
    let mut d = Detected::default();
    let mut interstitial = false;
    let mut title = String::new();
    let mut turnstile: Option<Frame> = None;
    let mut anchor: Option<(Frame, bool, bool)> = None; // frame, invisible, enterprise
    let mut bframe: Option<Frame> = None;
    let mut hcap: Option<Frame> = None;
    let mut hcap_challenge: Option<Frame> = None;
    let mut v3: Option<(String, bool)> = None;
    let mut sitekey_attr: Vec<KeyedWidget> = Vec::new();
    let mut recaptcha_passed = false;
    let mut stack = vec![doc];
    let mut in_title = false;
    while let Some(n) = stack.pop() {
        let name = n.get("nodeName").and_then(Value::as_str).unwrap_or("").to_ascii_uppercase();
        let backend = n.get("backendNodeId").and_then(Value::as_i64).unwrap_or(0);
        match name.as_str() {
            "IFRAME" => {
                let src = attr(n, "src").unwrap_or("").to_owned();
                let f = Frame { backend, src: src.clone() };
                if src.contains("challenges.cloudflare.com") {
                    turnstile.get_or_insert(f);
                } else if src.contains("/recaptcha/") && src.contains("/anchor") {
                    let invisible = query_param(&src, "size").as_deref() == Some("invisible");
                    anchor.get_or_insert((f, invisible, src.contains("/enterprise/")));
                } else if src.contains("/recaptcha/") && src.contains("/bframe") {
                    bframe.get_or_insert(f);
                } else if src.contains("hcaptcha.com") && src.contains("frame=checkbox") {
                    if attr(n, "data-hcaptcha-response").is_some_and(|v| !v.is_empty()) {
                        d.passed = true;
                    }
                    hcap.get_or_insert(f);
                } else if src.contains("hcaptcha.com") && src.contains("frame=challenge") {
                    hcap_challenge.get_or_insert(f);
                }
            }
            "INPUT" if attr(n, "type").is_some_and(|t| t.eq_ignore_ascii_case("checkbox")) => {
                if names_the_check(n) {
                    d.checkbox.get_or_insert(backend);
                }
            }
            "DIV" | "SPAN" | "BUTTON" if attr(n, "role") == Some("checkbox") => {
                if names_the_check(n) {
                    d.checkbox.get_or_insert(backend);
                }
            }
            "SCRIPT" => {
                if let Some(src) = attr(n, "src") {
                    if src.contains("/cdn-cgi/challenge-platform/") && !src.contains("/turnstile/") {
                        interstitial = true;
                    }
                    if (src.contains("recaptcha/api.js") || src.contains("recaptcha/enterprise.js"))
                        && let Some(k) = query_param(src, "render").filter(|k| k != "explicit" && k != "onload")
                    {
                        v3 = Some((k, src.contains("enterprise.js")));
                    }
                }
            }
            "INPUT" => {
                let n_attr = attr(n, "name").unwrap_or("");
                if n_attr == "cf-turnstile-response"
                    || (n_attr.ends_with("_response") && attr(n, "id").is_some_and(|i| i.starts_with("cf-chl-widget")))
                {
                    d.turnstile_inputs.push(backend);
                    if attr(n, "value").is_some_and(|v| v.len() > 20) {
                        d.passed = true;
                    }
                }
            }
            "TITLE" => in_title = true,
            "#TEXT" if in_title => {
                title = n.get("nodeValue").and_then(Value::as_str).unwrap_or("").trim().to_owned();
                in_title = false;
            }
            _ => {}
        }
        if let Some(key) = attr(n, "data-sitekey") {
            let class = attr(n, "class").unwrap_or("").to_owned();
            sitekey_attr.push(KeyedWidget {
                class,
                key: key.to_owned(),
                action: attr(n, "data-action").map(str::to_owned),
                callback: attr(n, "data-callback").map(str::to_owned),
                size: attr(n, "data-size").map(str::to_owned),
            });
        }
        if name == "TEXTAREA"
            && attr(n, "name") == Some("g-recaptcha-response")
            && attrs(n).iter().any(|(k, v)| *k == "value" && v.len() > 20)
        {
            recaptcha_passed = true;
        }
        if name == "#TEXT"
            && let Some(t) = n.get("nodeValue").and_then(Value::as_str)
            && t.contains("_cf_chl_opt")
        {
            interstitial = true;
        }
        for key in ["children", "shadowRoots"] {
            if let Some(list) = n.get(key).and_then(Value::as_array) {
                // Reverse so the walk keeps document order (first iframe wins).
                stack.extend(list.iter().rev());
            }
        }
        if let Some(doc) = n.get("contentDocument") {
            stack.push(doc);
        }
    }
    let is_moment = is_moment(&title);
    let attr_for = |needle: &str| sitekey_attr.iter().find(|w| w.class.contains(needle)).cloned();
    if (interstitial && (turnstile.is_some() || is_moment)) || (is_moment && turnstile.is_some()) {
        d.kind = Some(Kind::CloudflareChallenge);
        d.site_key = turnstile.as_ref().and_then(|f| turnstile_key(&f.src));
        d.widget = turnstile;
    } else if let Some(f) =
        turnstile.clone().or_else(|| attr_for("cf-turnstile").map(|_| Frame { backend: 0, src: String::new() }))
    {
        d.kind = Some(Kind::Turnstile);
        let a = attr_for("cf-turnstile");
        d.site_key = a.as_ref().map(|a| a.key.clone()).or_else(|| turnstile_key(&f.src));
        d.action = a.as_ref().and_then(|a| a.action.clone());
        d.callback = a.as_ref().and_then(|a| a.callback.clone());
        d.widget = turnstile;
    } else if let Some((f, invisible, enterprise)) = anchor.clone().filter(|(_, inv, _)| !inv || v3.is_none()) {
        d.kind = Some(Kind::RecaptchaV2 { invisible, enterprise });
        let a = attr_for("g-recaptcha");
        d.site_key = query_param(&f.src, "k").or_else(|| a.as_ref().map(|a| a.key.clone()));
        d.action = a.as_ref().and_then(|a| a.action.clone());
        d.callback = a.as_ref().and_then(|a| a.callback.clone());
        d.challenge = bframe;
        d.widget = (!invisible).then_some(f);
        d.passed |= recaptcha_passed;
    } else if let Some(f) =
        hcap.clone().or_else(|| attr_for("h-captcha").map(|_| Frame { backend: 0, src: String::new() }))
    {
        d.kind = Some(Kind::HCaptcha);
        d.site_key = hash_param(&f.src, "sitekey").or_else(|| attr_for("h-captcha").map(|a| a.key));
        d.challenge = hcap_challenge;
        d.widget = hcap;
    } else if let Some((key, enterprise)) = v3 {
        d.kind = Some(Kind::RecaptchaV3 { enterprise });
        let a = attr_for("g-recaptcha");
        d.site_key = a.as_ref().map(|a| a.key.clone()).or(Some(key));
        d.action = a.as_ref().and_then(|a| a.action.clone());
        d.callback = a.as_ref().and_then(|a| a.callback.clone());
        d.passed |= recaptcha_passed;
    } else if let Some(a) = attr_for("g-recaptcha") {
        d.kind = Some(Kind::RecaptchaV2 { invisible: a.size.as_deref() == Some("invisible"), enterprise: false });
        d.site_key = Some(a.key);
        d.action = a.action;
        d.callback = a.callback;
        d.passed |= recaptcha_passed;
    }
    if d.widget.as_ref().is_some_and(|w| w.backend == 0) {
        d.widget = None;
    }
    // The box is only used with a widget on the page; a backend id of 0 names nothing.
    d.checkbox = d.checkbox.filter(|b| *b != 0 && d.kind.is_some());
    d
}

/// Isolated-world check of the response fields script-set values live in (a textarea's value is
/// not an attribute): `true` when a reCAPTCHA or hCaptcha token is there.
pub const TOKEN_PRESENT_JS: &str = r#"(() => {
  const long = (e) => (e && typeof e.value === 'string' && e.value.length > 20);
  return [...document.querySelectorAll('textarea[name="g-recaptcha-response"], textarea[name="h-captcha-response"], input[name="cf-turnstile-response"]')].some(long);
})()"#;

/// Main-world script (one argument: `[token, kind, callbackName]`) that hands a solved token to
/// the page: fills every response field and calls the widget's callback (`data-callback`, the
/// callback registered with `grecaptcha.render` or `turnstile.render`). Returns what it did.
#[must_use]
pub fn inject_js(token: &str, kind: Kind, callback: Option<&str>) -> String {
    let args = serde_json::json!([token, kind.id(), callback.unwrap_or("")]);
    format!(
        r#"(([token, kind, cbName]) => {{
  const did = [];
  const fill = (sel) => document.querySelectorAll(sel).forEach((e) => {{ e.value = token; did.push('field'); }});
  if (kind.startsWith('recaptcha')) {{
    fill('textarea[name="g-recaptcha-response"], textarea.g-recaptcha-response');
    if (kind === 'recaptcha_v3') {{
      for (const g of [window.grecaptcha, window.grecaptcha && window.grecaptcha.enterprise]) {{
        if (g) {{ g.execute = () => Promise.resolve(token); g.getResponse = () => token; did.push('execute'); }}
      }}
    }}
  }} else if (kind === 'hcaptcha') {{
    fill('textarea[name="h-captcha-response"], textarea[name="g-recaptcha-response"]');
  }} else {{
    fill('input[name="cf-turnstile-response"]');
  }}
  const call = (f) => {{ try {{ f(token); did.push('callback'); return true; }} catch (e) {{ did.push('callback failed: ' + e); return true; }} }};
  const named = (n) => n && n.split('.').reduce((o, k) => (o ? o[k] : undefined), window);
  if (cbName && typeof named(cbName) === 'function') {{ call(named(cbName)); return did; }}
  const cfg = window.___grecaptcha_cfg;
  if (kind.startsWith('recaptcha') && cfg && cfg.clients) {{
    const seen = new Set();
    const walk = (o, depth) => {{
      if (!o || typeof o !== 'object' || depth > 5 || seen.has(o)) return false;
      seen.add(o);
      for (const k of Object.keys(o)) {{
        const v = o[k];
        if (k === 'callback') {{
          if (typeof v === 'function') return call(v);
          if (typeof v === 'string' && typeof named(v) === 'function') return call(named(v));
        }}
        if (walk(v, depth + 1)) return true;
      }}
      return false;
    }};
    for (const c of Object.values(cfg.clients)) if (walk(c, 0)) break;
  }}
  return did;
}})({args})"#
    )
}

#[cfg(test)]
#[path = "captcha_tests.rs"]
mod tests;
