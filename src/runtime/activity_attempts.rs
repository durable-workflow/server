//! How often an activity is tried, and what history keeps of its attempts
//! (Server #2106).
//!
//! An activity without a policy has no limit on attempts. The Server applies
//! that default when it schedules the activity, so it's the same for every
//! SDK, `dw` and plain HTTP. The policy in force is the execution's
//! `retry_policy`, with `max_attempts: null` for "no limit". History keeps
//! what the code named in `retry_policy` and the policy in force beside it,
//! because a released Rust worker stops a run whose recorded policy holds
//! values its code didn't name.
//!
//! Without a limit, history needs one. It takes the first ten attempts. Of
//! the later ones only the last is kept, in the execution's own record, and
//! the event that ends the activity takes it into history.
use super::activity_failures::retry_policy;
use super::store::now;
use super::transaction::Transaction;
use super::{Result, backend::Backend};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

/// `server_capabilities`: an activity whose policy names no number of
/// attempts has no limit.
pub(super) const CAPABILITY: &str = "unlimited_activity_attempts";

/// The waits in seconds between attempts when the policy names none. The
/// last one repeats.
pub(super) const DEFAULT_WAITS: [i64; 8] = [1, 2, 4, 8, 16, 32, 64, 100];

/// How many attempts of an activity history takes one by one.
pub(super) const IN_HISTORY: i64 = 10;

/// How many of the latest attempts keep their rows after those.
const LATEST_KEPT: i64 = 10;

/// The execution's own record in `activity_options`. An activity scheduled
/// before the record existed has none, and its history stays complete.
const RECORD: &str = "attempt_record";

/// The snapshot field with the policy in force.
pub(super) const IN_FORCE: &str = "effective_retry_policy";

/// The most text of an error the record repeats, in characters.
const MESSAGE_LIMIT: usize = 2000;

/// A policy in force, and which of its fields the code left out.
pub(super) struct Scheduled {
    pub(super) policy: Option<Value>,
    left_out: Vec<&'static str>,
}

impl Scheduled {
    /// Writes the record that marks an activity scheduled under these rules.
    pub(super) fn open_record(&self, options: &mut Option<Value>) {
        options.get_or_insert_with(|| json!({}))[RECORD] = json!({"left_out": self.left_out});
    }
}

/// The policy a schedule command puts in force. `default_attempts` is the
/// operator's `DW_ACTIVITY_DEFAULT_MAX_ATTEMPTS`; none means no limit.
pub(super) fn scheduled_policy(command: &Value, default_attempts: Option<i64>) -> Result<Scheduled> {
    let named = |field: &str| command["retry_policy"].get(field).filter(|value| !value.is_null());
    let authored = retry_policy(command)?;
    // One attempt for everything unnamed is how it was before 3.77.0.
    if default_attempts == Some(1) || named("max_attempts").is_some() {
        return Ok(Scheduled { policy: authored, left_out: Vec::new() });
    }
    let mut left_out = vec!["max_attempts"];
    let mut policy = match authored {
        Some(policy) => policy,
        None => retry_policy(&json!({"retry_policy": {"max_attempts": 1}}))?.expect("a policy that names a field"),
    };
    policy["max_attempts"] = json!(default_attempts);
    if named("backoff_seconds").and_then(Value::as_array).is_none_or(Vec::is_empty) {
        policy["backoff_seconds"] = json!(DEFAULT_WAITS);
        left_out.push("backoff_seconds");
    }
    if named("non_retryable_error_types").is_none() {
        left_out.push("non_retryable_error_types");
    }
    Ok(Scheduled { policy: Some(policy), left_out })
}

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

/// Splits the policy in force into what the code named and, when that isn't
/// all of it, the policy itself: the two fields of an event's snapshot.
pub(super) fn recorded_policy(policy: Option<Value>, options: Option<&Value>) -> (Value, Option<Value>) {
    let left_out: Vec<&str> = options
        .and_then(|options| options[RECORD]["left_out"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let Some(policy) = policy else {
        return (Value::Null, None);
    };
    if left_out.is_empty() {
        return (policy, None);
    }
    let mut named = policy.clone();
    if let Some(fields) = named.as_object_mut() {
        fields.retain(|field, _| !left_out.contains(&field.as_str()));
        if fields.iter().all(|(field, value)| field == "snapshot_version" || value.is_null()) {
            named = Value::Null;
        }
    }
    (named, Some(policy))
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

/// Whether the execution was scheduled with a record of its attempts.
pub(super) fn has_record(options: &Value) -> bool {
    options[RECORD].is_object()
}

/// Brings an activity's state read from history up to the attempt that its
/// execution is at, once history no longer takes each one.
pub(super) fn past_history(state: &mut Value, row: &Value) {
    let open = matches!(row["status"].as_str(), Some("pending" | "running"));
    if !open || !has_record(&row["activity_options"]) || row["attempt_count"].as_i64().is_none_or(|count| count <= IN_HISTORY) {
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

/// The attempt of `ActivityRetryScheduled` as a failure.
fn failure_of(payload: &Value, at: DateTime<Utc>) -> Value {
    let (kind, error) = if payload["failure_reason"].is_string() {
        ("worker_lost", &payload["failure_reason"])
    } else if payload["timeout_kind"].is_string() {
        ("timeout", &payload["timeout_kind"])
    } else {
        ("failure", &payload["exception_type"])
    };
    let message = payload["message"].as_str().map(|text| text.chars().take(MESSAGE_LIMIT).collect::<String>());
    json!({"attempt": payload["retry_after_attempt"], "kind": kind, "type": error, "message": message,
        "at": super::cooperative::timestamp(at), "next_attempt_at": payload["retry_available_at"]})
}

/// What an event says about the attempts of a remote activity.
enum Step {
    /// An attempt started, reported progress or will be followed by another.
    Attempt,
    /// The activity ended.
    End,
}

fn step(event_type: &str, payload: &Value) -> Option<Step> {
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

store_methods! {
    /// Keeps an activity's own record up to date with an event about it.
    /// Returns whether the event stays out of history. The event that ends
    /// an activity first takes its last attempt into history and names the
    /// last failure.
    pub(super) async fn record_activity_step(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        event_type: &str,
        payload: &mut Value,
        task_id: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<bool> {
        let Some(step) = step(event_type, payload) else {
            return Ok(false);
        };
        let Some(execution) = payload["activity_execution_id"].as_str().map(str::to_owned) else {
            return Ok(false);
        };
        let Some(row) = Self::query("SELECT activity_options,arguments FROM activity_executions WHERE id=$1 AND workflow_run_id=$2")
            .bind(&execution).bind(run_id).fetch_optional(&mut **tx).await?
        else {
            return Ok(false);
        };
        let Some(mut options) = DB::optional_document_row(&row, "activity_options")?.filter(|options| options[RECORD].is_object()) else {
            return Ok(false);
        };
        let mut record = options[RECORD].take();
        let count = payload["activity"]["attempt_count"].as_i64().unwrap_or(0);
        let late = count > IN_HISTORY;
        match step {
            Step::Attempt => {
                if event_type == "ActivityRetryScheduled" {
                    record["last_failure"] = failure_of(payload, at);
                }
                if late {
                    // The arguments stay in their own column.
                    let mut kept = payload.clone();
                    if let Some(activity) = kept["activity"].as_object_mut() {
                        activity.remove("arguments");
                    }
                    let kept = json!({"event_type": event_type, "payload": kept, "task_id": task_id});
                    match event_type {
                        "ActivityStarted" => record["attempt"] = json!([kept]),
                        _ => {
                            if event_type == "ActivityHeartbeatRecorded" && !payload["progress"]["details"].is_null() {
                                record["heartbeat"] = json!({"details": payload["progress"]["details"], "heartbeat_at": payload["heartbeat_at"]});
                            }
                            // One heartbeat stands for all of its attempt.
                            if let Some(events) = record["attempt"].as_array_mut() {
                                events.retain(|event| event["event_type"] != event_type);
                                events.push(kept);
                            }
                        }
                    }
                }
            }
            Step::End => {
                if let Some(Value::Array(events)) = record.as_object_mut().and_then(|record| record.remove("attempt")) {
                    let arguments = DB::optional_string(&row, "arguments")?.map(|arguments| super::wire(&arguments));
                    for event in events {
                        Self::attempt_into_history(tx, run_id, event, arguments.as_ref(), count).await?;
                    }
                }
                if let Some(mut failure) = record.get("last_failure").filter(|failure| failure.is_object()).cloned() {
                    if let Some(fields) = failure.as_object_mut() {
                        fields.remove("next_attempt_at");
                    }
                    payload["last_failure"] = failure;
                }
            }
        }
        options[RECORD] = record;
        Self::query("UPDATE activity_executions SET activity_options=$1 WHERE id=$2")
            .bind(DB::document(&options)).bind(&execution).execute(&mut **tx).await?;
        if !(late && matches!(step, Step::Attempt)) {
            return Ok(false);
        }
        Self::project_event(tx, run_id, event_type, payload, at).await?;
        tx.summary_changed(run_id);
        Ok(true)
    }

    async fn attempt_into_history(
        tx: &mut Transaction<'_, DB>, run_id: &str, mut event: Value, arguments: Option<&Value>, count: i64,
    ) -> Result<()> {
        let kind = event["event_type"].as_str().unwrap_or_default().to_owned();
        let task = event["task_id"].as_str().map(str::to_owned);
        let mut payload = event["payload"].take();
        if let Some(arguments) = arguments {
            payload["activity"]["arguments"] = arguments.clone();
        }
        // The attempts between the tenth and this one are counted, not kept.
        if kind == "ActivityStarted" && count > IN_HISTORY + 1 {
            payload["attempts_not_recorded"] = json!({"first": IN_HISTORY + 1, "last": count - 1});
        }
        let sequence = Self::allocate_history_sequence(tx, run_id).await?;
        Self::record_allocated(tx, run_id, sequence, &kind, payload, task.as_deref(), None, None, false).await?;
        Ok(())
    }

    /// Before attempt `count` starts: drops the row and the task of the
    /// attempt that is now neither one of the first nor of the latest ones.
    pub(super) async fn drop_old_attempt(tx: &mut Transaction<'_, DB>, activity: &DB::Row, count: i64) -> Result<()> {
        let old = count - LATEST_KEPT;
        if old <= IN_HISTORY
            || DB::optional_document_row(activity, "activity_options")?.is_none_or(|options| !options[RECORD].is_object())
        {
            return Ok(());
        }
        let execution = DB::string(activity, "id")?;
        let Some(attempt) = Self::query("SELECT id,workflow_task_id FROM activity_attempts WHERE activity_execution_id=$1 AND attempt_number=$2 AND status<>'running'")
            .bind(&execution).bind(old).fetch_optional(&mut **tx).await?
        else {
            return Ok(());
        };
        Self::query("DELETE FROM activity_attempts WHERE id=$1").bind(DB::string(&attempt, "id")?).execute(&mut **tx).await?;
        if let Some(task) = DB::optional_string(&attempt, "workflow_task_id")? {
            Self::query("DELETE FROM workflow_tasks WHERE id=$1 AND status IN ('completed','cancelled','failed')")
                .bind(task).execute(&mut **tx).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(policy: Value) -> Value {
        json!({"type": "schedule_activity", "retry_policy": policy})
    }

    #[test]
    fn a_missing_policy_has_no_limit_and_growing_waits() {
        let scheduled = scheduled_policy(&command(Value::Null), None).unwrap();
        let policy = scheduled.policy.clone().unwrap();
        assert_eq!((max_attempts(&policy), exhausted(&policy, i64::from(i32::MAX))), (None, false));
        assert_eq!([1, 2, 7, 8, 9, 5000].map(|count| wait_after(&policy, count)), [1, 2, 64, 100, 100, 100]);
        let mut options = None;
        scheduled.open_record(&mut options);
        assert_eq!(recorded_policy(Some(policy.clone()), options.as_ref()), (Value::Null, Some(policy)));
    }

    #[test]
    fn a_policy_without_a_number_keeps_what_it_names() {
        let mut named = command(json!({"non_retryable_error_types": ["CardDeclined"]}));
        named["start_to_close_timeout"] = json!(30);
        let scheduled = scheduled_policy(&named, None).unwrap();
        let policy = scheduled.policy.clone().unwrap();
        assert_eq!(max_attempts(&policy), None);
        assert_eq!(policy["non_retryable_error_types"], json!(["CardDeclined"]));
        let mut options = None;
        scheduled.open_record(&mut options);
        let named = recorded_policy(Some(policy), options.as_ref()).0;
        assert_eq!((&named["non_retryable_error_types"], &named["start_to_close_timeout"]), (&json!(["CardDeclined"]), &json!(30)));
        assert!(named.get("max_attempts").is_none() && named.get("backoff_seconds").is_none(), "{named}");
        let waits = scheduled_policy(&command(json!({"backoff_seconds": [5]})), None).unwrap().policy.unwrap();
        assert_eq!((max_attempts(&waits), wait_after(&waits, 40)), (None, 5));
    }

    #[test]
    fn a_number_and_the_operators_default_hold() {
        for (policy, default, max) in [(json!({"max_attempts": 1}), None, 1), (json!({"max_attempts": 3}), Some(7), 3),
            (json!({"backoff_seconds": [1]}), Some(7), 7), (json!({"backoff_seconds": [1]}), Some(1), 1)] {
            let policy = scheduled_policy(&command(policy), default).unwrap().policy.unwrap();
            assert_eq!(max_attempts(&policy), Some(max));
            super::super::activity_deadlines::validate_policy(&policy).unwrap();
        }
        assert_eq!(scheduled_policy(&command(Value::Null), Some(1)).unwrap().policy, None);
        // What was recorded without a policy keeps its one attempt.
        assert_eq!([max_attempts(&Value::Null), max_attempts(&json!({}))], [Some(1), Some(1)]);
    }

    #[test]
    fn a_stored_policy_without_a_limit_is_valid() {
        let policy = scheduled_policy(&command(Value::Null), None).unwrap().policy.unwrap();
        super::super::activity_deadlines::validate_policy(&policy).unwrap();
        let mut broken = policy;
        broken["backoff_seconds"] = json!(["x"]);
        assert!(super::super::activity_deadlines::validate_policy(&broken).is_err());
    }
}
