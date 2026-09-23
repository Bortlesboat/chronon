use rusqlite::types::ValueRef;
use rustc_hash::FxHashSet;
use serde_json::json;

use crate::types::{QueryScope, TimeRange};

/// Collects `f`- or `s`-prefixed handles, in first-seen order, from every nested
/// `"id"` string in `groups`.
pub(crate) fn collect_handles(prefix: char, groups: &[&Vec<serde_json::Value>]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = FxHashSet::default();
    for value in groups.iter().flat_map(|group| group.iter()) {
        collect_handles_from_value(prefix, value, &mut seen, &mut out);
    }
    out
}

fn collect_handles_from_value(
    prefix: char,
    value: &serde_json::Value,
    seen: &mut FxHashSet<String>,
    out: &mut Vec<String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(id)) = map.get("id") {
                if id.starts_with(prefix) && seen.insert(id.clone()) {
                    out.push(id.clone());
                }
            }
            for child in map.values() {
                collect_handles_from_value(prefix, child, seen, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_handles_from_value(prefix, item, seen, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn scope_json(scope: &QueryScope) -> serde_json::Value {
    json!({
        "from_us": scope.from_us(),
        "to_us": scope.to_us(),
        "thread_id": scope.thread_id().map(|id| id.as_u64()),
        "process_id": scope.process_id().map(|id| id.as_u32())
    })
}

pub(crate) fn range_json(range: &TimeRange) -> serde_json::Value {
    json!({
        "from_us": range.from_us(),
        "to_us": range.to_us()
    })
}

pub(crate) fn sql_value_to_json(value: ValueRef<'_>) -> serde_json::Value {
    match value {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(value) => json!(value),
        ValueRef::Real(value) => json!(value),
        ValueRef::Text(value) => json!(String::from_utf8_lossy(value).to_string()),
        ValueRef::Blob(value) => json!({
            "blob_bytes": value.len()
        }),
    }
}

pub(crate) fn frame_handle(frame_id: i64) -> String {
    format!("f{frame_id}")
}

pub(crate) fn stack_handle(stack_id: i64) -> String {
    format!("s{stack_id}")
}

pub(crate) fn percent(samples: i64, total: i64) -> f64 {
    if total <= 0 {
        0.0
    } else {
        ((samples as f64 / total as f64) * 10_000.0).round() / 100.0
    }
}
