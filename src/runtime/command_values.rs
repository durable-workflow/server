//! The values of a workflow's step that nothing can make valid (.github#989).
//!
//! Each text names the field, the rule and the value, for whoever reads it on
//! the run's page. It quotes numbers, truth values, null and short names. Of
//! anything else it says only the type, because an option can hold a user's
//! data.
use super::validation::trimmed;
use serde_json::Value;

/// The longest name that a text quotes, in characters.
const QUOTED: usize = 100;

/// Each command's names, with the words for them. The Server removes spaces
/// from the ends of a name, and the next replay would look for the untrimmed one.
const NAMES: &[(&str, &str, &str)] = &[
    ("schedule_activity", "activity_type", "activity type"),
    ("start_child_workflow", "workflow_type", "child workflow type"),
    ("record_version_marker", "change_id", "change ID"),
    ("signal_external_workflow", "signal_name", "signal name"),
    ("signal_external_workflow", "workflow_id", "workflow ID of the signal"),
    ("start_service_operation", "endpoint_name", "service endpoint name"),
    ("start_service_operation", "service_name", "service name"),
    ("start_service_operation", "operation_name", "service operation name"),
];

const TIMEOUTS: &[(&str, &[&str])] = &[
    ("schedule_activity", &["start_to_close_timeout", "schedule_to_start_timeout", "schedule_to_close_timeout", "heartbeat_timeout"]),
    ("start_child_workflow", &["execution_timeout_seconds", "run_timeout_seconds"]),
];

/// The errors of a completion's commands as the worker sent them, before any
/// space is removed.
pub(super) fn errors(commands: &[Value]) -> Vec<(String, Vec<String>)> {
    let mut found = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        let kind = command["type"].as_str().map(trimmed).unwrap_or_default();
        let mut add = |field: &str, message: String| found.push((format!("commands.{index}.{field}"), vec![message]));
        for (_, field, words) in NAMES.iter().filter(|(owner, ..)| *owner == kind) {
            match &command[*field] {
                Value::String(name) if trimmed(name).is_empty() => add(field, format!("The {words} must not be empty.")),
                Value::Null => add(field, format!("The {words} must not be empty.")),
                Value::String(name) => if let Some(message) = spaced(words, name) { add(field, message) },
                _ => {}
            }
        }
        // A member of nested groups has a key in each. The first wrong one is
        // enough. A local activity has run already.
        let groups = command["parallel_group_path"].as_array().into_iter().flatten();
        if kind != "record_local_activity" && let Some(message) = std::iter::once(command).chain(groups).filter_map(|group| group["selection_member_key"].as_str())
            .find_map(|key| if trimmed(key).is_empty() { Some("The key of a race member must not be empty.".to_owned()) } else { spaced("key of a race member", key) })
        {
            add("selection_member_key", message);
        }
        match kind {
            // Without a key, a condition is still a condition.
            "open_condition_wait" => if let Some(message) = command["condition_key"].as_str()
                .filter(|key| !trimmed(key).is_empty()).and_then(|key| spaced("condition key", key)) { add("condition_key", message) },
            "signal_external_workflow" => if let Some(run) = command["run_id"].as_str() {
                match trimmed(run) {
                    "" => add("run_id", "The run ID of the signal must not be empty.".into()),
                    _ => if let Some(message) = spaced("run ID of the signal", run) { add("run_id", message) },
                }
            },
            "record_side_effect" => {
                let stream = &command["workflow_stream"];
                let blank = |field: &str| match &stream[field] { Value::Null => true, value => value.as_str().is_some_and(|text| trimmed(text).is_empty()) };
                if stream.is_object() && blank("stream_name") {
                    add("workflow_stream.stream_name", "The name of the workflow stream must not be empty.".into());
                }
                if stream["operation"] == "error" && blank("error_reason") {
                    add("workflow_stream.error_reason", "The error reason of the workflow stream must not be empty.".into());
                }
            }
            "schedule_activity" | "start_child_workflow" => options(kind, command, &mut add),
            _ => {}
        }
    }
    found
}

fn options(kind: &str, command: &Value, add: &mut impl FnMut(&str, String)) {
    let (words, name) = if kind == "schedule_activity" { ("activity", "activity_type") } else { ("child workflow", "workflow_type") };
    let of = match command[name].as_str() {
        Some(name) => format!("of the {words} {}", quoted_name(name)),
        None => format!("of the {words}"),
    };
    if kind == "start_child_workflow" && command.get("queue")
        .is_some_and(|queue| queue.is_null() || queue.as_str().is_some_and(|name| trimmed(name).is_empty()))
    {
        add("queue", format!("The queue {of} must not be empty."));
    }
    let whole = |value: &Value, least: i64| value.is_null() || value.as_i64().is_some_and(|number| number >= least);
    for field in TIMEOUTS.iter().filter(|(owner, _)| *owner == kind).flat_map(|(_, fields)| *fields) {
        if !whole(&command[*field], 1) {
            add(field, format!("The {field} {of} must be a whole number of at least 1. It is {}.", quoted(&command[*field])));
        }
    }
    let policy = &command["retry_policy"];
    // An empty map can arrive as an empty list.
    if policy.is_null() || policy.as_array().is_some_and(Vec::is_empty) {
        return;
    }
    if !policy.is_object() {
        add("retry_policy", format!("The retry_policy {of} must be a map of options. It is {}.", quoted(policy)));
        return;
    }
    if !whole(&policy["max_attempts"], 1) {
        add("retry_policy.max_attempts",
            format!("The retry_policy.max_attempts {of} must be a whole number of at least 1. It is {}.", quoted(&policy["max_attempts"])));
    }
    match &policy["backoff_seconds"] {
        Value::Null => {}
        Value::Array(waits) => for (entry, wait) in waits.iter().enumerate() {
            if wait.is_null() || !whole(wait, 0) {
                add(&format!("retry_policy.backoff_seconds.{entry}"),
                    format!("An entry in retry_policy.backoff_seconds {of} must be a whole number of at least 0. It is {}.", quoted(wait)));
            }
        },
        other => add("retry_policy.backoff_seconds",
            format!("The retry_policy.backoff_seconds {of} must be a list. It is {}.", quoted(other))),
    }
    // A child workflow's empty entry is left out instead.
    if kind == "schedule_activity" {
        for (entry, name) in policy["non_retryable_error_types"].as_array().into_iter().flatten().enumerate() {
            if name.as_str().is_some_and(|name| name.trim().is_empty()) {
                add(&format!("retry_policy.non_retryable_error_types.{entry}"),
                    format!("An entry in retry_policy.non_retryable_error_types {of} must not be empty."));
            }
        }
    }
}

fn spaced(words: &str, name: &str) -> Option<String> {
    (trimmed(name) != name).then(|| format!("The {words} must not begin or end with a space. It is {}.", quoted_name(name)))
}

/// A name with its invisible characters spelled out.
fn quoted_name(name: &str) -> String {
    if name.chars().count() > QUOTED { "a long text".into() } else { format!("\"{}\"", name.escape_debug()) }
}

/// An option's number, truth value or null, and of anything else the type.
fn quoted(value: &Value) -> String {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.to_string(),
        Value::String(_) => "a text".into(),
        Value::Array(_) => "a list".into(),
        Value::Object(_) => "a map".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn of(command: Value) -> Vec<(String, String)> {
        errors(&[command]).into_iter().map(|(field, mut messages)| (field, messages.remove(0))).collect()
    }

    #[test]
    fn a_text_names_the_field_the_rule_and_the_value() {
        for (command, field, message) in [
            (json!({"type":"schedule_activity","activity_type":""}), "activity_type", "The activity type must not be empty."),
            (json!({"type":"schedule_activity"}), "activity_type", "The activity type must not be empty."),
            (json!({"type":"schedule_activity","activity_type":"charge "}), "activity_type",
                "The activity type must not begin or end with a space. It is \"charge \"."),
            (json!({"type":"schedule_activity","activity_type":"charge\u{200b}"}), "activity_type",
                "The activity type must not begin or end with a space. It is \"charge\\u{200b}\"."),
            (json!({"type":"start_child_workflow","workflow_type":" "}), "workflow_type", "The child workflow type must not be empty."),
            (json!({"type":"start_child_workflow","workflow_type":"x","queue":" "}), "queue",
                "The queue of the child workflow \"x\" must not be empty."),
            (json!({"type":"schedule_activity","activity_type":"x","start_to_close_timeout":true}), "start_to_close_timeout",
                "The start_to_close_timeout of the activity \"x\" must be a whole number of at least 1. It is true."),
            (json!({"type":"schedule_activity","activity_type":"x","heartbeat_timeout":"4111"}), "heartbeat_timeout",
                "The heartbeat_timeout of the activity \"x\" must be a whole number of at least 1. It is a text."),
            (json!({"type":"schedule_activity","activity_type":"x","heartbeat_timeout":1.5}), "heartbeat_timeout",
                "The heartbeat_timeout of the activity \"x\" must be a whole number of at least 1. It is 1.5."),
            (json!({"type":"start_child_workflow","workflow_type":"x","run_timeout_seconds":0}), "run_timeout_seconds",
                "The run_timeout_seconds of the child workflow \"x\" must be a whole number of at least 1. It is 0."),
            (json!({"type":"schedule_activity","activity_type":"x","retry_policy":[1]}), "retry_policy",
                "The retry_policy of the activity \"x\" must be a map of options. It is a list."),
            (json!({"type":"schedule_activity","activity_type":"x","retry_policy":{"max_attempts":{"card":"4111"}}}), "retry_policy.max_attempts",
                "The retry_policy.max_attempts of the activity \"x\" must be a whole number of at least 1. It is a map."),
            (json!({"type":"start_child_workflow","workflow_type":"x","retry_policy":{"backoff_seconds":5}}), "retry_policy.backoff_seconds",
                "The retry_policy.backoff_seconds of the child workflow \"x\" must be a list. It is 5."),
            (json!({"type":"schedule_activity","activity_type":"x","retry_policy":{"backoff_seconds":[1,null]}}), "retry_policy.backoff_seconds.1",
                "An entry in retry_policy.backoff_seconds of the activity \"x\" must be a whole number of at least 0. It is null."),
            (json!({"type":"schedule_activity","activity_type":"x","retry_policy":{"non_retryable_error_types":["A"," "]}}),
                "retry_policy.non_retryable_error_types.1",
                "An entry in retry_policy.non_retryable_error_types of the activity \"x\" must not be empty."),
            (json!({"type":"record_version_marker","change_id":"fix "}), "change_id",
                "The change ID must not begin or end with a space. It is \"fix \"."),
            (json!({"type":"start_timer","selection_member_key":"  "}), "selection_member_key", "The key of a race member must not be empty."),
            (json!({"type":"start_timer","selection_member_key":" a ","parallel_group_path":[{"selection_member_key":" a "}]}), "selection_member_key",
                "The key of a race member must not begin or end with a space. It is \" a \"."),
            (json!({"type":"start_timer","selection_member_key":0,"parallel_group_path":[{"selection_member_key":"b "},{"selection_member_key":0}]}),
                "selection_member_key", "The key of a race member must not begin or end with a space. It is \"b \"."),
            (json!({"type":"open_condition_wait","condition_key":"ready "}), "condition_key",
                "The condition key must not begin or end with a space. It is \"ready \"."),
            (json!({"type":"record_side_effect","workflow_stream":{"operation":"append","stream_name":""}}), "workflow_stream.stream_name",
                "The name of the workflow stream must not be empty."),
            (json!({"type":"record_side_effect","workflow_stream":{"operation":"error","stream_name":"s","error_reason":" "}}),
                "workflow_stream.error_reason", "The error reason of the workflow stream must not be empty."),
        ] {
            assert_eq!(of(command), [(format!("commands.0.{field}"), message.to_owned())]);
        }
        let long = of(json!({"type":"schedule_activity","activity_type":format!("{} ", "x".repeat(150))}));
        assert_eq!(long[0].1, "The activity type must not begin or end with a space. It is a long text.");
    }

    /// What works today, because nothing compares it on a replay.
    #[test]
    fn values_that_work_are_left_alone() {
        for command in [
            json!({"type":"schedule_activity","activity_type":"x","queue":"","retry_policy":[],"start_to_close_timeout":null}),
            json!({"type":"start_child_workflow","workflow_type":"x","queue":"q ","retry_policy":{"non_retryable_error_types":[""]}}),
            json!({"type":"open_condition_wait","condition_key":" "}),
            json!({"type":"record_side_effect","workflow_stream":{"operation":"error","stream_name":"s ","error_reason":"r "}}),
            // It has run already, and refusing it would run it again.
            json!({"type":"record_local_activity","activity_type":"charge ","selection_member_key":"a "}),
        ] {
            assert_eq!(of(command), []);
        }
    }
}
