//! Finding the element an action names: by a CSS selector, or by a ref of the latest snapshot.

use crate::browse::scripts::{CHECK_JS, CHECK_REF_JS, CLICK_JS, HOVER_JS, SELECT_JS, SELECT_REF_JS};
use crate::browse::{Driver, js_string, num};
use crate::cdp::Transport;
use serde_json::{Value, json};

impl<'g, T: Transport> Driver<'g, T> {
    /// The CSS selector or snapshot ref resolved to a backend node id, if it is a ref. `None`
    /// means a CSS selector. A snapshot is taken lazily when an action uses a ref and none exists.
    pub(super) async fn resolve_ref(&mut self, target: &str) -> Result<Option<i64>, String> {
        let Some(key) = ref_key(target) else { return Ok(None) };
        if self.refs.is_empty() {
            self.snapshot_ax(false).await.map_err(|e| format!("the accessibility tree could not be read: {e}"))?;
        }
        match self.refs.get(key).copied() {
            Some(backend) => Ok(Some(backend)),
            None => Err(format!("the accessibility snapshot has no element `{key}`; use a CSS selector or `click_ax`")),
        }
    }

    /// The centre of an element the CSS selector or snapshot ref names, or `None` when nothing
    /// matches.
    pub(super) async fn target_center(&mut self, target: &str) -> Result<Option<(f64, f64)>, String> {
        if let Some(backend) = self.resolve_ref(target).await? {
            return Ok(self.center_of(backend).await);
        }
        let at = self.eval(&format!("({CLICK_JS})({})", js_string(target))).await.map_err(|e| e.to_string())?;
        if at.is_null() {
            return Ok(None);
        }
        if at.get("hidden").and_then(Value::as_bool) == Some(true) {
            return Err(format!("the element `{target}` is not visible"));
        }
        Ok(Some((num(&at, "x"), num(&at, "y"))))
    }

    pub(super) async fn hover_point(&mut self, target: &str) -> Result<Option<(f64, f64)>, String> {
        if let Some(backend) = self.resolve_ref(target).await? {
            return Ok(self.center_of(backend).await);
        }
        let at = self.eval(&format!("({HOVER_JS})({})", js_string(target))).await.map_err(|e| e.to_string())?;
        if at.is_null() {
            return Ok(None);
        }
        if at.get("hidden").and_then(Value::as_bool) == Some(true) {
            return Err(format!("the element `{target}` is not visible"));
        }
        Ok(Some((num(&at, "x"), num(&at, "y"))))
    }

    /// The state of a checkbox/switch the selector or snapshot ref names, for [`Action::Check`].
    pub(super) async fn check_state(&mut self, target: &str) -> Result<Option<Value>, String> {
        if let Some(backend) = self.resolve_ref(target).await? {
            let state = self.node_call(backend, CHECK_REF_JS, json!([])).await.unwrap_or(Value::Null);
            if state.is_null() {
                return Err(format!("the element `{target}` from the snapshot is not on the page now"));
            }
            return Ok(Some(state));
        }
        let state = self.eval(&format!("({CHECK_JS})({})", js_string(target))).await.map_err(|e| e.to_string())?;
        if state.is_null() {
            return Ok(None);
        }
        Ok(Some(state))
    }

    /// Chooses an option of a `<select>` the selector or snapshot ref names.
    pub(super) async fn select_option(
        &mut self,
        target: &str,
        value: Option<&str>,
        label: Option<&str>,
    ) -> Result<Option<Value>, String> {
        if let Some(backend) = self.resolve_ref(target).await? {
            let args = json!([
                {"value": value.unwrap_or_default(), "type": "string"},
                {"value": label.unwrap_or_default(), "type": "string"}
            ]);
            let result = self.node_call(backend, SELECT_REF_JS, args).await.unwrap_or(Value::Null);
            if result.is_null() {
                return Err(format!("the element `{target}` from the snapshot is not on the page now"));
            }
            return Ok(Some(result));
        }
        let result = self
            .eval(&format!(
                "({SELECT_JS})({}, {}, {})",
                js_string(target),
                js_string(value.unwrap_or_default()),
                js_string(label.unwrap_or_default())
            ))
            .await
            .map_err(|e| e.to_string())?;
        if result.is_null() {
            return Ok(None);
        }
        Ok(Some(result))
    }

    /// An element's centre in the main frame, after scrolling it into view.
    pub(super) async fn center_of(&mut self, backend: i64) -> Option<(f64, f64)> {
        let session = self.session.clone();
        let _ = self.call(Some(&session), "DOM.scrollIntoViewIfNeeded", json!({"backendNodeId": backend})).await;
        let bm = self.call(Some(&session), "DOM.getBoxModel", json!({"backendNodeId": backend})).await.ok()?;
        let q = bm.pointer("/model/content")?.as_array()?;
        if q.len() < 8 {
            return None;
        }
        let xs: Vec<f64> = [0, 2, 4, 6].iter().filter_map(|i| q.get(*i)?.as_f64()).collect();
        let ys: Vec<f64> = [1, 3, 5, 7].iter().filter_map(|i| q.get(*i)?.as_f64()).collect();
        if xs.len() != 4 || ys.len() != 4 {
            return None;
        }
        let (min_x, max_x) =
            xs.iter().copied().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
        let (min_y, max_y) =
            ys.iter().copied().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
        if !(min_x.is_finite() && max_x.is_finite() && min_y.is_finite() && max_y.is_finite()) {
            return None;
        }
        Some(((min_x + max_x) / 2.0, (min_y + max_y) / 2.0))
    }

    /// Calls `function` on the DOM node a backend id names (a response field may sit in a closed
    /// shadow root, where `document.querySelectorAll` cannot see it and a `value` attribute is
    /// not the live property). Returns the function's value.
    pub(in crate::browse) async fn node_call(&mut self, backend: i64, function: &str, args: Value) -> Option<Value> {
        let obj = self.page("DOM.resolveNode", json!({"backendNodeId": backend})).await.ok()?;
        let object_id = obj.pointer("/object/objectId")?.as_str()?.to_owned();
        let r = self
            .page(
                "Runtime.callFunctionOn",
                json!({"objectId": object_id, "functionDeclaration": function, "arguments": args,
                       "returnByValue": true}),
            )
            .await
            .ok()?;
        r.pointer("/result/value").cloned()
    }
}

/// The snapshot ref named by `target` (`e12`, `@e12` or `ref=e12`), else `None` (a CSS selector).
pub(super) fn ref_key(target: &str) -> Option<&str> {
    let trimmed = target.trim();
    let rest = trimmed.strip_prefix("ref=").or_else(|| trimmed.strip_prefix('@')).unwrap_or(trimmed);
    let digits = rest.strip_prefix('e')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(rest)
}
