//! Transport-neutral results that adapters render: files and redacted views.

use serde_json::Value;

/// A file for the client to save.
pub(crate) struct Download {
    pub(crate) name: String,
    pub(crate) content_type: &'static str,
    pub(crate) body: Vec<u8>,
}

/// Removes the internal `_private` markers projections put on private rows, and reports whether the view
/// contains private inventory (marked rows or rows flagged `privateResource`).
pub(crate) fn redact(mut view: Value) -> (Value, bool) {
    let private = contains_private(&view);
    strip_marker(&mut view);
    (view, private)
}

fn contains_private(value: &Value) -> bool {
    match value {
        Value::Array(rows) => rows.iter().any(contains_private),
        Value::Object(fields) => {
            fields.get("privateResource").and_then(Value::as_bool) == Some(true)
                || fields.get("_private").and_then(Value::as_bool) == Some(true)
                || fields.values().any(contains_private)
        }
        _ => false,
    }
}

fn strip_marker(value: &mut Value) {
    match value {
        Value::Array(rows) => rows.iter_mut().for_each(strip_marker),
        Value::Object(fields) => {
            fields.remove("_private");
            fields.values_mut().for_each(strip_marker);
        }
        _ => {}
    }
}
