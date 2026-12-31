//! How deep the JSON of a request may nest where the Server stores it as JSON.
//!
//! MariaDB stores at most 31 levels and MySQL at most 100, so every database gets
//! the same limit, and a mistake shows in development on SQLite, too. A payload
//! has its own limit (`codec::nesting`), because it's stored encoded.
use serde_json::Value;

/// Less than MariaDB's 31, because the Server puts a field into a document of its own.
pub(super) const MAX_LEVELS: usize = 24;

/// The members that hold payloads.
const PAYLOADS: [&str; 4] = ["input", "signal_input", "arguments", "result"];

/// The members besides the body itself in which a payload can stand as JSON.
const AROUND_PAYLOADS: [&str; 4] = ["action", "commands", "continuation", "failure"];

/// The name of a field in a request to `route` that nests too deep. An imported
/// history isn't checked: it keeps its events.
pub(super) fn refused(body: &Value, route: &str) -> Option<String> {
    if route.starts_with("/api/workflows/import/") { None } else { too_deep(body, 1, true, "") }
}

/// Whether the JSON the Server makes of a payload is one every database stores.
pub(super) fn storable(value: &Value) -> bool {
    too_deep(value, 1, false, "").is_none()
}

pub(super) fn message(field: &str) -> String {
    format!("The {field} field nests too deep. Outside of payloads, a request may nest at most {MAX_LEVELS} lists and objects.")
}

/// `around` is whether the members of `value` can be payloads. `field` stops
/// growing where they can't.
fn too_deep(value: &Value, level: usize, around: bool, field: &str) -> Option<String> {
    if (value.is_array() || value.is_object()) && level > MAX_LEVELS {
        return Some(field.to_owned());
    }
    let name = |name: &str| if !around { field.to_owned() } else if field.is_empty() { name.to_owned() } else { format!("{field}.{name}") };
    match value {
        Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| too_deep(item, level + 1, around, &name(&index.to_string()))),
        Value::Object(members) => members.iter()
            .filter(|(key, value)| !(around && (PAYLOADS.contains(&key.as_str()) || value["codec"] == "avro-json")))
            .find_map(|(key, value)| too_deep(value, level + 1, around && AROUND_PAYLOADS.contains(&key.as_str()), &name(key))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lists(levels: usize) -> Value {
        (0..levels).fold(json!(1), |inner, _| json!([inner]))
    }

    fn field(body: Value) -> Option<String> {
        refused(&body, "/api/workflows")
    }

    #[test]
    fn a_field_is_named_up_to_where_its_own_json_begins() {
        assert_eq!(field(json!({"memo": {"a": lists(22)}})), None);
        assert_eq!(field(json!({"memo": {"a": lists(23)}})).as_deref(), Some("memo"));
        assert_eq!(field(json!({"commands": [{}, {"attempts": [{"heartbeats": [{"details": lists(30)}]}]}]})).as_deref(), Some("commands.1.attempts"));
        assert_eq!(field(json!({"failure": {"details": lists(30)}})).as_deref(), Some("failure.details"));
    }

    #[test]
    fn a_payload_nests_deeper_but_not_a_field_with_a_payload_s_name() {
        let avro_json = json!({"codec": "avro-json", "avro_json": lists(200)});
        for body in [json!({"input": lists(200)}), json!({"action": {"input": lists(200)}}), json!({"details": avro_json}),
            json!({"commands": [{"entries": avro_json}]})]
        {
            assert_eq!(field(body.clone()), None, "{body}");
        }
        for body in [json!({"memo": {"input": lists(200)}}), json!({"items": [{"payload": avro_json}]})] {
            assert!(field(body.clone()).is_some(), "{body}");
        }
        assert_eq!(refused(&json!({"memo": lists(200)}), "/api/workflows/import/history"), None);
    }
}
