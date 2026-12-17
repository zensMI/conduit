use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// Applies `default_args` (filling only keys missing from `args`) and `locked_args`
/// (always overwriting caller-provided values) to a tool's JSON arguments.
///
/// If `args` is not a JSON object (e.g. `Value::Null`), an empty JSON object is created first.
pub fn apply_arg_overrides(
    args: Value,
    default_args: &BTreeMap<String, Value>,
    locked_args: &BTreeMap<String, Value>,
) -> Value {
    let mut map = match args {
        Value::Object(obj) => obj,
        _ => Map::new(),
    };

    for (key, val) in default_args {
        map.entry(key.clone()).or_insert_with(|| val.clone());
    }

    for (key, val) in locked_args {
        map.insert(key.clone(), val.clone());
    }

    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_args_fill_missing_keys_without_overwriting_caller_keys() {
        let mut defaults = BTreeMap::new();
        defaults.insert("limit".to_string(), json!(25));
        defaults.insert("format".to_string(), json!("json"));

        let locked = BTreeMap::new();

        let caller = json!({ "limit": 5, "query": "rust" });
        let out = apply_arg_overrides(caller, &defaults, &locked);
        assert_eq!(
            out,
            json!({ "limit": 5, "query": "rust", "format": "json" })
        );

        let from_null = apply_arg_overrides(Value::Null, &defaults, &locked);
        assert_eq!(from_null, json!({ "limit": 25, "format": "json" }));
    }

    #[test]
    fn locked_args_always_override_caller_and_default_keys() {
        let mut defaults = BTreeMap::new();
        defaults.insert("env".to_string(), json!("staging"));
        defaults.insert("region".to_string(), json!("us-east-1"));

        let mut locked = BTreeMap::new();
        locked.insert("env".to_string(), json!("production"));
        locked.insert("read_only".to_string(), json!(true));

        let caller = json!({ "env": "dev", "read_only": false, "id": 42 });
        let out = apply_arg_overrides(caller, &defaults, &locked);
        assert_eq!(
            out,
            json!({
                "env": "production",
                "read_only": true,
                "region": "us-east-1",
                "id": 42
            })
        );
    }
}
