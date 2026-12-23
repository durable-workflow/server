//! How often an activity is tried, and what history keeps of its attempts
//! (Server #2106).
//!
//! An activity whose policy names no number of attempts has no limit. In its
//! `retry_policy` that is `max_attempts: null`.
//!
//! Without a limit, history needs one. It takes the first ten attempts. Of
//! the later ones only the last is kept, in the execution's own record, and
//! the event that ends the activity takes it into history.
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

/// The waits in seconds between attempts when the policy names none. The
/// last one repeats.
pub(super) const DEFAULT_WAITS: [i64; 8] = [1, 2, 4, 8, 16, 32, 64, 100];

/// How many attempts of an activity history takes one by one.
pub(super) const IN_HISTORY: i64 = 10;

/// How many of the latest attempts keep their rows after those.
pub(super) const LATEST_KEPT: i64 = 10;

/// The execution's own record in `activity_options`.
pub(super) const RECORD: &str = "attempt_record";

/// The most text of an error the record repeats, in characters.
const MESSAGE_LIMIT: usize = 2000;

/// How many attempts a stored policy allows; none means no limit. An
/// activity recorded without a policy has one.
pub(super) fn max_attempts(policy: &Value) -> Option<i64> {
    match policy.get("max_attempts") {
        Some(Value::Null) => None,
        Some(value) => Some(value.as_i64().unwrap_or(1)),
        None => Some(1),
    }
}

/// Whether attempt `count` was the last one the policy allows.
pub(super) fn exhausted(policy: &Value, count: i64) -> bool {
    max_attempts(policy).is_some_and(|max| count >= max)
}

/// The wait in seconds after attempt `count`.
pub(super) fn wait_after(policy: &Value, count: i64) -> i64 {
    policy["backoff_seconds"]
        .as_array()
        .and_then(|waits| waits.get((count - 1).max(0) as usize).or_else(|| waits.last()))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

/// "attempt 14", or "attempt 2 of 3" when the policy has a limit.
pub(super) fn attempt_label(count: i64, policy: &Value) -> String {
    match max_attempts(policy) {
        None => format!("attempt {count}"),
        Some(max) => format!("attempt {count} of {}", max.max(1)),
    }
}

/// The last failed attempt of an activity in `status`, as the views show it:
/// with the time of the next attempt while the activity waits for it.
pub(super) fn last_failure(options: &Value, status: &str) -> Value {
    let mut failure = options[RECORD]["last_failure"].clone();
    if status != "pending"
        && let Some(fields) = failure.as_object_mut()
    {
        fields.remove("next_attempt_at");
    }
    failure
}

/// Brings an activity's state read from history up to the attempt that its
/// execution is at, once history no longer takes each one.
pub(super) fn past_history(state: &mut Value, row: &Value) {
    let open = matches!(row["status"].as_str(), Some("pending" | "running"));
    if !open || !row["activity_options"][RECORD].is_object() || row["attempt_count"].as_i64().is_none_or(|count| count <= IN_HISTORY) {
        return;
    }
    for (field, column) in [("status", "status"), ("attempt_count", "attempt_count"), ("attempt_id", "current_attempt_id"),
        ("started_at", "started_at"), ("last_heartbeat_at", "last_heartbeat_at")] {
        state[field] = row[column].clone();
    }
}

/// The retry that a pending activity waits for, when history doesn't hold it.
pub(super) fn late_retry(options: Option<&Value>) -> Option<&Value> {
    options?[RECORD]["attempt"].as_array()?.iter()
        .find(|event| event["event_type"] == "ActivityRetryScheduled").map(|event| &event["payload"])
}

/// The details of the latest heartbeat that history doesn't hold.
pub(super) fn late_heartbeat(options: Option<&Value>) -> Option<(Value, Value)> {
    let heartbeat = options?[RECORD].get("heartbeat")?;
    Some((heartbeat["details"].clone(), heartbeat["heartbeat_at"].clone()))
}

/// A time as history and the worker protocol write it.
pub(super) fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// The attempt of `ActivityRetryScheduled` as a failure.
pub(super) fn failure_of(payload: &Value, at: DateTime<Utc>) -> Value {
    let (kind, error) = if payload["failure_reason"].is_string() {
        ("worker_lost", &payload["failure_reason"])
    } else if payload["timeout_kind"].is_string() {
        ("timeout", &payload["timeout_kind"])
    } else {
        ("failure", &payload["exception_type"])
    };
    let message = payload["message"].as_str().map(|text| text.chars().take(MESSAGE_LIMIT).collect::<String>());
    json!({"attempt": payload["retry_after_attempt"], "kind": kind, "type": error, "message": message,
        "at": timestamp(at), "next_attempt_at": payload["retry_available_at"]})
}

/// What an event says about the attempts of a remote activity.
pub(super) enum Step {
    /// An attempt started, reported progress or will be followed by another.
    Attempt,
    /// The activity ended.
    End,
}

pub(super) fn step(event_type: &str, payload: &Value) -> Option<Step> {
    if payload["local_activity"] == true {
        return None;
    }
    let count = payload["activity"]["attempt_count"].as_i64()?;
    match event_type {
        "ActivityRetryScheduled" => Some(Step::Attempt),
        "ActivityStarted" | "ActivityHeartbeatRecorded" if count > IN_HISTORY => Some(Step::Attempt),
        "ActivityCompleted" | "ActivityFailed" | "ActivityTimedOut" | "ActivityCancelled" if count > 0 => Some(Step::End),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_without_a_number_has_no_limit() {
        let policy = json!({"max_attempts": null, "backoff_seconds": DEFAULT_WAITS});
        assert_eq!((max_attempts(&policy), exhausted(&policy, i64::from(i32::MAX))), (None, false));
        assert_eq!([1, 2, 7, 8, 9, 5000].map(|count| wait_after(&policy, count)), [1, 2, 64, 100, 100, 100]);
        assert_eq!(attempt_label(14, &policy), "attempt 14");
        assert_eq!(attempt_label(2, &json!({"max_attempts": 3})), "attempt 2 of 3");
        // What was recorded without a policy keeps its one attempt.
        assert_eq!([max_attempts(&Value::Null), max_attempts(&json!({}))], [Some(1), Some(1)]);
    }
}
