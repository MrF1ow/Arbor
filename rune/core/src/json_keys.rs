//! The order of keys in the JSON that v0.6.3 wrote and read.
//!
//! v0.6.3 held JSON objects in key order, so every object it wrote or handed on had its keys in
//! alphabetical order. This crate keeps the order a file had (`preserve_order`), so what has to
//! match v0.6.3 byte for byte puts its keys in that order itself.

use serde_json::Value;

/// `value` with the keys of every object, however deep, in alphabetical order.
pub fn sorted_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), sorted_keys(&map[key])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}
