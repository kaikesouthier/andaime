//! A look that signed in on the project's own form for its one page. The next one signs in the same way, once and
//! for all of its pages.

use super::session::handed_out;
use andaime_web::browse::look::is_sign_in;
use serde_json::{Map, Value, json};

/// Puts into `how` what the `actions` of the call `input` did to get in, if they did.
pub(super) fn takes_the_form(how: &mut Map<String, Value>, input: &Value) {
    if how.contains_key("sign_in") {
        return;
    }
    let own: Vec<String> = handed_out(how).into_iter().map(str::to_owned).collect();
    let cookies = || how.get("cookies").and_then(Value::as_object).into_iter().flat_map(Map::values);
    // A session of the project's own may have let it in: then nobody saw the form.
    if cookies().any(|c| !own.iter().any(|o| c == o)) {
        return;
    }
    if let Some(sign_in) = signed_in(input) {
        how.remove("cookies");
        how.insert("sign_in".into(), sign_in);
    }
}

/// The `sign_in` that does once for all pages what the `actions` of `input` did for its one page: they typed a
/// password and sent it, on the way to a page that is not the form itself.
fn signed_in(input: &Value) -> Option<Value> {
    let actions = input.get("actions")?.as_array()?;
    let [page] = input.get("pages")?.as_array()?.as_slice() else { return None };
    let page = page.as_str().or_else(|| page.get("path")?.as_str()).filter(|page| !is_sign_in(page))?;
    let into = |action: &Value| action.get("type").and_then(Value::as_str).map(str::to_ascii_lowercase);
    let at = actions.iter().position(|action| into(action).is_some_and(|field| field.contains("pass")))?;
    let sends = |action: &Value| {
        action.get("submit").and_then(Value::as_bool).unwrap_or_default()
            || ["click", "click_ax", "key"].iter().any(|does| action.get(*does).is_some())
    };
    actions.iter().skip(at).any(sends).then(|| json!({"page": page, "actions": actions}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn way(input: &Value) -> Value {
        let mut how: Map<String, Value> =
            input.as_object().unwrap().clone().into_iter().filter(|(key, _)| key == "cookies").collect();
        takes_the_form(&mut how, input);
        Value::Object(how)
    }

    #[test]
    fn who_signed_in_on_the_form_shows_the_others_how() {
        let form = json!([{"type": "#username", "text": "admin"}, {"type": "#password", "text": "test"},
            {"click": "button[type=submit]"}]);
        let look = |pages: Value, cookies: Value| json!({"pages": pages, "actions": form, "cookies": cookies});
        let signs_in = json!({"sign_in": {"page": "/plans", "actions": form}});
        assert_eq!(way(&look(json!(["/plans"]), json!({}))), signs_in);
        assert_eq!(way(&look(json!([{"path": "/plans"}]), json!({}))), signs_in);
        let old = json!({"session": "9f63dac5de9a4dd9cda2603d8e43863f"});
        assert_eq!(way(&look(json!(["/plans"]), old)), signs_in, "a dead session is of no use beside it");

        let own = json!({"session": "dev-session-token"});
        assert_eq!(way(&look(json!(["/plans"]), own.clone())), json!({"cookies": own}), "that one may have let it in");
        assert_eq!(
            way(&look(json!(["/login?next=/plans"]), json!({}))),
            json!({"cookies": {}}),
            "the form was looked at"
        );
    }

    #[test]
    fn what_else_is_done_on_a_page_is_no_way_in() {
        let look = |actions: Value| way(&json!({"pages": ["/plans"], "actions": actions}));
        for actions in [
            json!([]),
            json!([{"click": "#menu"}]),
            json!([{"type": "#search", "text": "php", "submit": true}]),
            json!([{"click": "#show"}, {"type": "#new-password", "text": "typed and never sent"}]),
        ] {
            assert_eq!(look(actions.clone()), json!({}), "{actions}");
        }
        let sent = json!([{"type": "[name=password]", "text": "test", "submit": true}]);
        assert_eq!(look(sent.clone()), json!({"sign_in": {"page": "/plans", "actions": sent}}));
    }
}
