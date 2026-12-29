//! What an answer may look like, said as the panel says it, and whether one does.

use serde_json::Value;

/// A schema as `panel/src/schema.ts` writes them.
#[derive(Clone)]
pub(super) enum S {
    Str,
    Num,
    Bool,
    Nullable(Box<S>),
    Optional(Box<S>),
    Array(Box<S>),
    OneOf(&'static [&'static str]),
    Object(Vec<(&'static str, S)>),
}

pub(super) fn null(s: S) -> S {
    S::Nullable(Box::new(s))
}
pub(super) fn opt(s: S) -> S {
    S::Optional(Box::new(s))
}
pub(super) fn arr(s: S) -> S {
    S::Array(Box::new(s))
}
pub(super) fn obj(fields: &[(&'static str, S)]) -> S {
    S::Object(fields.to_vec())
}

/// Panics naming the first value that does not match, as the panel's `check` throws.
fn check(v: Option<&Value>, s: &S, path: &str) {
    match s {
        S::Optional(inner) => {
            if v.is_some() {
                check(v, inner, path);
            }
        }
        S::Nullable(inner) => {
            if v != Some(&Value::Null) {
                check(v, inner, path);
            }
        }
        S::Str => assert!(v.is_some_and(Value::is_string), "{path}: expected a string, got {v:?}"),
        S::Num => {
            assert!(v.and_then(Value::as_f64).is_some_and(f64::is_finite), "{path}: expected a number, got {v:?}");
        }
        S::Bool => assert!(v.is_some_and(Value::is_boolean), "{path}: expected a boolean, got {v:?}"),
        S::OneOf(values) => {
            let s = v.and_then(Value::as_str);
            assert!(s.is_some_and(|s| values.contains(&s)), "{path}: expected one of {values:?}, got {v:?}");
        }
        S::Array(item) => {
            let items = v.and_then(Value::as_array).unwrap_or_else(|| panic!("{path}: expected an array, got {v:?}"));
            for (i, x) in items.iter().enumerate() {
                check(Some(x), item, &format!("{path}[{i}]"));
            }
        }
        S::Object(fields) => {
            assert!(v.is_some_and(Value::is_object), "{path}: expected an object, got {v:?}");
            let v = v.unwrap();
            for (key, sub) in fields {
                check(v.get(*key), sub, &format!("{path}.{key}"));
            }
        }
    }
}

pub(super) fn valid(v: &Value, s: &S) {
    check(Some(v), s, "$");
}
