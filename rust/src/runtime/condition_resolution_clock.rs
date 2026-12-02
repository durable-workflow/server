use chrono::{DateTime, Utc};
use serde_json::{Value, json};

pub(super) const CLOCK: &str = "condition_wait_resolution_clock";
pub(super) const POLICY: &str = "condition_wait_resolution_clock_policy";
pub(super) const AUTHORING: &str = "condition_wait_resolution_clock_authoring";
pub(super) const CONFIRMATION: &str = "condition_wait_resolution_clock_wait_id";
pub(super) const CLAIM_HISTORY_SEQUENCE: &str = "condition_wait_resolution_clock_claim_history_sequence";
const TASK_START: &str = "task_start_v1";
const SCHEMA: &str = "durable-workflow.condition-wait-resolution-clock/v1";

pub(super) fn candidate(at: DateTime<Utc>) -> Value {
    json!({"schema": SCHEMA, "resolved_at": super::cooperative::timestamp(at)})
}

pub(super) fn enabled(capabilities: &Value) -> bool {
    capabilities.as_array().is_some_and(|flags| flags.iter().any(|flag| flag == CLOCK))
}

pub(super) fn marked(opening: &Value) -> bool {
    opening[POLICY] == TASK_START
}

pub(super) fn validate_open(command: &Value) -> super::Result<()> {
    if command.get(POLICY).is_none()
        || (marked(command)
            && command["condition_wait_occurrence_id"].as_str().is_some_and(|id| !id.trim().is_empty())
            && !super::selections::present(command)
            && command["cancellation_scope_id"].is_null())
    {
        return Ok(());
    }
    Err(super::refuse(axum::http::StatusCode::UNPROCESSABLE_ENTITY, "invalid_condition_wait_resolution_clock_policy"))
}

pub(super) fn confirmation(body: Option<&Value>) -> super::Result<Option<&str>> {
    body.and_then(|body| body.get(CONFIRMATION))
        .map(|value| {
            value.as_str().filter(|id| !id.is_empty() && id.len() <= 191)
                .ok_or_else(|| super::refuse(axum::http::StatusCode::UNPROCESSABLE_ENTITY, "invalid_condition_wait_resolution_clock_confirmation"))
        })
        .transpose()
}

pub(super) fn mismatch() -> super::RuntimeError {
    super::refuse(axum::http::StatusCode::CONFLICT, "condition_wait_resolution_clock_wait_mismatch")
}

pub(super) fn authoring_required() -> super::RuntimeError {
    super::refuse(axum::http::StatusCode::CONFLICT, "condition_wait_resolution_clock_authoring_required")
}

pub(super) fn opening_visible_to(task: &Value, opening_sequence: i64) -> bool {
    task[super::cooperative::CLAIM_KEY][CLAIM_HISTORY_SEQUENCE].as_i64()
        .is_some_and(|last| opening_sequence <= last)
}

pub(super) fn authorized(task: &Value) -> bool {
    task[super::cooperative::CLAIM_KEY][AUTHORING] == true
}

pub(super) fn instant(task: &Value) -> Option<DateTime<Utc>> {
    let clock = task.get(CLOCK)?;
    let encoded = clock["resolved_at"].as_str()?;
    let at = DateTime::parse_from_rfc3339(encoded).ok()?.with_timezone(&Utc);
    (clock["schema"] == SCHEMA && super::cooperative::timestamp(at) == encoded).then_some(at)
}

pub(super) fn claimed_candidate<'a>(task: &'a Value, wait_id: &str) -> Option<&'a Value> {
    let claim = &task[super::cooperative::CLAIM_KEY];
    (authorized(task) && claim[CONFIRMATION] == wait_id).then(|| task.get(CLOCK)).flatten()
}
