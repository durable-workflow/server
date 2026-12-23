//! The rules a workflow task completion is checked with before anything
//! else, ownership included.
use super::Result;
use super::validation::{Rule, Rules, errors, failure};
use serde_json::{Value, json};

const REQ: Rule = Rule::Required;
const NUL: Rule = Rule::Nullable;
const STR: Rule = Rule::String;
const LIST: Rule = Rule::List;
const OBJ: Rule = Rule::Object;
const INT: Rule = Rule::Integer;
const BOOL: Rule = Rule::Boolean;
const SOME: Rule = Rule::Sometimes;
const NO: Rule = Rule::Prohibited;
const fn min(least: i64) -> Rule {
    Rule::Min(least)
}
const fn max(most: i64) -> Rule {
    Rule::Max(most)
}
const fn one_of(values: &'static [&'static str]) -> Rule {
    Rule::In(values)
}
const STREAM: Rule = Rule::RequiredWith("commands.*.workflow_stream");
const STICKY: Rule = Rule::RequiredWith("sticky_cache");
const CLEANUP: Rule = Rule::RequiredWith("commands.*.cancellation_cleanup");
const OUTCOMES: &[&str] = &["completed", "failed", "timed_out", "cancelled"];
const TIMEOUT_KINDS: &[&str] = &["start_to_close", "schedule_to_close", "heartbeat"];

const RULES: &Rules = &[
    ("lease_owner", &[REQ, STR]),
    ("workflow_task_attempt", &[REQ, INT, min(1)]),
    ("commands", &[REQ, LIST, min(1)]),
    ("sticky_cache", &[NUL, OBJ]),
    ("sticky_cache.worker_id", &[STICKY, STR, max(255)]),
    ("sticky_cache.workflow_id", &[STICKY, STR, max(255)]),
    ("sticky_cache.run_id", &[STICKY, STR, max(255)]),
    ("sticky_cache.build_id", &[STICKY, STR, max(255)]),
    ("sticky_cache.ttl_seconds", &[STICKY, INT, min(1), max(3600)]),
    // Native only (Server #1017): the cached boundary of a worker that
    // advertises `sticky_history_suffix`.
    ("sticky_cache.history_last_sequence", &[NUL, INT, min(1)]),
    ("sticky_cache.metrics", &[NUL, OBJ]),
    ("sticky_cache.metrics.hit", &[NUL, INT, min(0)]),
    ("sticky_cache.metrics.miss", &[NUL, INT, min(0)]),
    ("sticky_cache.metrics.eviction", &[NUL, INT, min(0)]),
    ("sticky_cache.metrics.forced_cold_replay", &[NUL, INT, min(0)]),
    ("commands.*.type", &[REQ, STR]),
    ("commands.*.selection_group_id", &[SOME, STR]),
    ("commands.*.member_index", &[SOME, INT, min(0)]),
    ("commands.*.member_base_sequence", &[SOME, INT, min(1)]),
    ("commands.*.member_size", &[SOME, INT, min(1)]),
    ("commands.*.operation_kind", &[SOME, STR]),
    ("commands.*.operation_identity", &[SOME, STR]),
    ("commands.*.cancellation_scope_id", &[SOME, STR, min(1), max(255)]),
    ("commands.*.cancellation_cleanup", &[SOME, REQ, Rule::Members(&["scope_id", "request_id", "delivery_history_event_id"])]),
    ("commands.*.cancellation_cleanup.scope_id", &[SOME, REQ, STR, max(255)]),
    ("commands.*.cancellation_cleanup.request_id", &[CLEANUP, STR, max(255)]),
    ("commands.*.cancellation_cleanup.delivery_history_event_id", &[CLEANUP, STR, max(255)]),
    // The open wait projection stores it as workflow_run_waits.target_type,
    // varchar(191) (Server #607).
    ("commands.*.activity_type", &[NUL, STR, max(191)]),
    ("commands.*.connection", &[NUL, STR, max(255)]),
    ("commands.*.queue", &[NUL, STR, max(255)]),
    ("commands.*.retry_policy", &[NUL, OBJ]),
    ("commands.*.retry_policy.max_attempts", &[NUL, INT, min(1)]),
    ("commands.*.retry_policy.backoff_seconds", &[NUL, LIST]),
    ("commands.*.retry_policy.backoff_seconds.*", &[INT, min(0)]),
    ("commands.*.retry_policy.non_retryable_error_types", &[NUL, LIST]),
    ("commands.*.retry_policy.non_retryable_error_types.*", &[STR]),
    ("commands.*.start_to_close_timeout", &[NUL, INT, min(1)]),
    ("commands.*.schedule_to_start_timeout", &[NUL, INT, min(1)]),
    ("commands.*.schedule_to_close_timeout", &[NUL, INT, min(1)]),
    ("commands.*.heartbeat_timeout", &[NUL, INT, min(1)]),
    ("commands.*.execution_mode", &[NUL, STR, one_of(&["local"])]),
    ("commands.*.outcome", &[NUL, STR, one_of(OUTCOMES)]),
    ("commands.*.attempts", &[NUL, LIST, max(100)]),
    ("commands.*.attempts.*.attempt_id", &[NUL, STR, max(255)]),
    ("commands.*.attempts.*.attempt_number", &[REQ, INT, min(1)]),
    ("commands.*.attempts.*.outcome", &[REQ, STR, one_of(OUTCOMES)]),
    ("commands.*.attempts.*.duration_ms", &[NUL, INT, min(0)]),
    ("commands.*.attempts.*.message", &[NUL, STR]),
    ("commands.*.attempts.*.exception_type", &[NUL, STR, max(255)]),
    ("commands.*.attempts.*.non_retryable", &[NUL, BOOL]),
    ("commands.*.attempts.*.timeout_kind", &[NUL, STR, one_of(TIMEOUT_KINDS)]),
    ("commands.*.attempts.*.retry_reason", &[NUL, STR, one_of(&["failure", "timeout", "cold_replay"])]),
    ("commands.*.attempts.*.backoff_seconds", &[NUL, INT, min(0)]),
    ("commands.*.attempts.*.heartbeats", &[NUL, LIST, max(1000)]),
    ("commands.*.attempts.*.heartbeats.*.details", &[NUL, OBJ]),
    ("commands.*.attempts.*.heartbeats.*.elapsed_ms", &[NUL, INT, min(0)]),
    ("commands.*.worker_session", &[NUL, OBJ]),
    ("commands.*.worker_session.session_id", &[NUL, STR, max(255)]),
    ("commands.*.worker_session.connection", &[NUL, STR, max(255)]),
    ("commands.*.worker_session.queue", &[NUL, STR, max(255)]),
    ("commands.*.worker_session.requirements", &[NUL, LIST]),
    ("commands.*.worker_session.requirements.*", &[STR, max(255)]),
    ("commands.*.worker_session.lease_seconds", &[NUL, INT, min(1), max(super::worker_sessions::MAX_LEASE_SECONDS)]),
    ("commands.*.worker_session.ttl_seconds", &[NUL, INT, min(1), max(super::worker_sessions::MAX_TTL_SECONDS)]),
    ("commands.*.worker_session.max_concurrent_activities", &[NUL, INT, min(1), max(super::worker_sessions::MAX_CONCURRENT_ACTIVITIES)]),
    ("commands.*.worker_session.create_if_missing", &[NUL, BOOL]),
    ("commands.*.worker_session.allow_reacquire_after_failure", &[NUL, BOOL]),
    ("commands.*.execution_timeout_seconds", &[NUL, INT, min(1)]),
    ("commands.*.run_timeout_seconds", &[NUL, INT, min(1)]),
    // Server #1201: a child's own timeout cleanup allowance.
    ("commands.*.timeout_cleanup_seconds", &[NUL, INT, min(1), max(super::timeout_cleanup::MAX_ALLOWANCE_SECONDS)]),
    ("commands.*.workflow_type", &[NUL, STR, max(255)]),
    ("commands.*.delay_seconds", &[NUL, INT, min(0)]),
    ("commands.*.message", &[NUL, STR]),
    ("commands.*.timeout_kind", &[NUL, STR, one_of(TIMEOUT_KINDS)]),
    ("commands.*.payload_codec", &[NUL, STR]),
    ("commands.*.update_id", &[NUL, STR]),
    // A failure's class is stored as workflow_failures.exception_class,
    // varchar(255); a local activity record stores its exception_type
    // there (Server #607).
    ("commands.*.exception_class", &[NUL, STR, max(255)]),
    ("commands.*.exception_type", &[NUL, STR, max(255)]),
    ("commands.*.exception", &[NUL, OBJ]),
    ("commands.*.failed_step_sequence", &[NUL, INT, min(1)]),
    ("commands.*.failed_activity_execution_id", &[NUL, STR, max(255)]),
    ("commands.*.change_id", &[NUL, STR]),
    ("commands.*.version", &[NUL, INT]),
    ("commands.*.min_supported", &[NUL, INT]),
    ("commands.*.max_supported", &[NUL, INT]),
    ("commands.*.attributes", &[NUL, OBJ]),
    ("commands.*.attribute_types", &[NUL, OBJ]),
    ("commands.*.attribute_types.*", &[STR]),
    ("commands.*.entries", &[NUL, OBJ]),
    ("commands.*.non_retryable", &[NUL, BOOL]),
    ("commands.*.parent_close_policy", &[NUL, STR]),
    ("commands.*.cancellation_policy", &[NUL, STR, one_of(&["try_cancel", "wait_cancellation_completed", "abandon"])]),
    ("commands.*.condition_key", &[NUL, STR, max(191)]),
    ("commands.*.condition_definition_fingerprint", &[NUL, STR, max(191)]),
    ("commands.*.condition_wait_occurrence_id", &[NUL, STR]),
    // An open signal wait stores it as workflow_run_waits.target_name, varchar(191).
    ("commands.*.signal_name", &[NUL, STR, max(191)]),
    ("commands.*.timeout_seconds", &[NUL, INT, min(0)]),
    ("commands.*.endpoint_name", &[NUL, STR, max(191)]),
    ("commands.*.service_name", &[NUL, STR, max(191)]),
    ("commands.*.operation_name", &[NUL, STR, max(191)]),
    ("commands.*.namespace", &[NUL, STR, max(191)]),
    ("commands.*.caller_namespace", &[NUL, STR, max(191)]),
    ("commands.*.service_call_id", &[NUL, STR, max(191)]),
    ("commands.*.idempotency_key", &[NUL, STR, max(191)]),
    ("commands.*.mode_override", &[NUL, STR, one_of(&["sync", "async"])]),
    ("commands.*.wait_for", &[NUL, STR, one_of(&["accepted", "completed"])]),
    ("commands.*.wait_timeout_seconds", &[NUL, INT, min(0)]),
    ("commands.*.target_workflow_instance_id", &[NUL, STR, max(191)]),
    ("commands.*.target_workflow_run_id", &[NUL, STR, max(191)]),
    ("commands.*.business_key", &[NUL, STR, max(191)]),
    ("commands.*.labels", &[NUL, OBJ]),
    ("commands.*.memo", &[NUL, OBJ]),
    ("commands.*.search_attributes", &[NUL, OBJ]),
    ("commands.*.duplicate_start_policy", &[NUL, STR, one_of(&["reject_duplicate", "return_existing_active"])]),
    ("commands.*.metadata", &[NUL, OBJ]),
    ("commands.*.request_payload_reference", &[NUL, STR, max(191)]),
    ("commands.*.principal_subject", &[NO]),
    ("commands.*.principal_method", &[NO]),
    ("commands.*.principal_roles", &[NO]),
    ("commands.*.principal_tenant", &[NO]),
    ("commands.*.principal_claims", &[NO]),
    ("commands.*.parallel_group_id", &[NUL, STR]),
    ("commands.*.parallel_group_kind", &[NUL, STR]),
    ("commands.*.parallel_group_mode", &[NUL, STR]),
    ("commands.*.parallel_group_base_sequence", &[NUL, INT, min(1)]),
    ("commands.*.parallel_group_size", &[NUL, INT, min(1)]),
    ("commands.*.parallel_group_index", &[NUL, INT, min(0)]),
    ("commands.*.selection_member_index", &[NUL, INT, min(0)]),
    ("commands.*.selection_member_base_sequence", &[NUL, INT, min(1)]),
    ("commands.*.selection_member_size", &[NUL, INT, min(1)]),
    ("commands.*.selection_member_kind", &[NUL, STR]),
    ("commands.*.parallel_group_path", &[NUL, LIST]),
    ("commands.*.parallel_group_path.*.parallel_group_id", &[REQ, STR]),
    ("commands.*.parallel_group_path.*.parallel_group_kind", &[REQ, STR]),
    ("commands.*.parallel_group_path.*.parallel_group_mode", &[NUL, STR]),
    ("commands.*.parallel_group_path.*.parallel_group_base_sequence", &[REQ, INT, min(1)]),
    ("commands.*.parallel_group_path.*.parallel_group_size", &[REQ, INT, min(1)]),
    ("commands.*.parallel_group_path.*.parallel_group_index", &[REQ, INT, min(0)]),
    ("commands.*.parallel_group_path.*.selection_member_index", &[NUL, INT, min(0)]),
    ("commands.*.parallel_group_path.*.selection_member_base_sequence", &[NUL, INT, min(1)]),
    ("commands.*.parallel_group_path.*.selection_member_size", &[NUL, INT, min(1)]),
    ("commands.*.parallel_group_path.*.selection_member_kind", &[NUL, STR]),
    ("commands.*.workflow_stream", &[NUL, OBJ]),
    ("commands.*.workflow_stream.operation", &[STREAM, STR, one_of(&["append", "close", "error"])]),
    ("commands.*.workflow_stream.stream_name", &[STREAM, STR, max(191)]),
    ("commands.*.workflow_stream.command_identity", &[STREAM, STR, max(191)]),
    ("commands.*.workflow_stream.command_ordinal", &[STREAM, INT, min(0)]),
    ("commands.*.workflow_stream.items", &[NUL, LIST, max(100)]),
    ("commands.*.workflow_stream.items.*", &[OBJ]),
    ("commands.*.workflow_stream.items.*.payload_reference", &[NUL, STR, max(191)]),
    ("commands.*.workflow_stream.items.*.payload_codec", &[NUL, STR, max(64)]),
    ("commands.*.workflow_stream.items.*.idempotency_key", &[NUL, STR, max(191)]),
    ("commands.*.workflow_stream.items.*.item_type", &[NUL, STR, max(64)]),
    ("commands.*.workflow_stream.items.*.content_type", &[NUL, STR, max(191)]),
    // Server #774.
    ("commands.*.workflow_stream.max_pending_items", &[NUL, INT, min(1), max(10_000)]),
    ("commands.*.workflow_stream.error_reason", &[NUL, STR, max(191)]),
    ("commands.*.workflow_stream.retention_seconds", &[NUL, INT, min(1), max(2_592_000)]),
];

/// The completion's fields once every rule passes.
pub(super) fn checked(body: Value, protocol: Option<&str>) -> Result<Value> {
    // This enum is exact on the wire. Check it before trimming can make
    // an authored value like "promoted " look valid.
    if let Some(commands) = body["commands"].as_array() {
        for command in commands.iter().filter(|command| {
            command["type"].as_str().is_some_and(|kind| kind.trim() == "continue_as_new")
        }) {
            super::continuations::validate_target_build(command, protocol)?;
        }
    }
    let body = super::validation::request_fields(body);
    let advancing_without_commands = body["commands"].as_array().is_some_and(Vec::is_empty)
        && (super::sdk_behavior_flags::has_additions(&body)
            || super::condition_resolution_clock::confirmation(Some(&body))?.is_some());
    let mut found = errors(&body, RULES);
    found.retain(|(field, _)| !advancing_without_commands || field != "commands");
    if let Some(error) = failure(found) {
        return Err(error);
    }
    if let Some(commands) = body["commands"].as_array() {
        for found in [parallel_preflight(commands), controller_scopes(commands)] {
            if let Some(error) = failure(found) {
                return Err(error);
            }
        }
    }
    Ok(body)
}

/// The parallel metadata's errors across the batch: parallel fields on
/// a command that is not a parallel leaf, and a leaf's invalid metadata.
fn parallel_preflight(commands: &[Value]) -> Vec<(String, Vec<String>)> {
    let mut found = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        let Some(kind) = command.get("type").and_then(Value::as_str) else {
            continue;
        };
        if PARALLEL_LEAVES.contains(&kind) {
            found.extend(parallel_metadata_error(index, kind, command));
            continue;
        }
        for field in PARALLEL_FIELDS.iter().filter(|field| has_value(command, field)) {
            found.push((format!("commands.{index}.{field}"),
                vec![format!("{field} is only supported for activity, timer, and child-workflow scheduling commands.")]));
        }
    }
    found
}

fn has_value(command: &Value, field: &str) -> bool {
    command.get(field).is_some_and(|value| !value.is_null())
}

/// The errors of fields on commands that don't take them, and of bounds that
/// contradict each other.
fn controller_scopes(commands: &[Value]) -> Vec<(String, Vec<String>)> {
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    let mut add = |field: String, message: String| match found.iter_mut().find(|(seen, _)| *seen == field) {
        Some((_, messages)) => messages.push(message),
        None => found.push((field, vec![message])),
    };
    let int = |command: &Value, field: &str| command.get(field).and_then(Value::as_i64);
    for (index, command) in commands.iter().enumerate() {
        let Some(kind) = command.get("type").and_then(Value::as_str) else {
            continue;
        };
        let at = |field: &str| format!("commands.{index}.{field}");
        if has_value(command, "retry_policy")
            && !matches!(kind, "schedule_activity" | "record_local_activity" | "prepare_local_activity" | "start_child_workflow")
        {
            add(at("retry_policy"), "retry_policy is only supported for schedule_activity and start_child_workflow commands.".into());
        }
        for field in ["start_to_close_timeout", "schedule_to_start_timeout", "schedule_to_close_timeout", "heartbeat_timeout"] {
            if has_value(command, field) && !matches!(kind, "schedule_activity" | "record_local_activity" | "prepare_local_activity") {
                add(at(field), format!("{field} is only supported for schedule_activity commands."));
            }
        }
        if command.get("workflow_id").is_some() && !matches!(kind, "start_child_workflow" | super::external_signals::COMMAND) {
            add(at("workflow_id"), "workflow_id only applies to start_child_workflow and signal_external_workflow.".into());
        }
        // Native's child start turn (Server #966): `result`, the default, or
        // `started`.
        if kind == "start_child_workflow"
            && has_value(command, "await")
            && !matches!(command["await"].as_str(), Some(super::children::AWAIT_RESULT | super::children::AWAIT_STARTED))
        {
            add(at("await"), "await must be result or started.".into());
        }
        if has_value(command, "worker_session") && kind != "schedule_activity" {
            add(at("worker_session"), "worker_session is only supported for schedule_activity commands.".into());
        }
        for field in ["execution_timeout_seconds", "run_timeout_seconds", "timeout_cleanup_seconds"] {
            if has_value(command, field) && kind != "start_child_workflow" {
                add(at(field), format!("{field} is only supported for start_child_workflow commands."));
            }
        }
        if has_value(command, "cancellation_policy")
            && !matches!(kind, "start_child_workflow" | "schedule_activity" | "prepare_local_activity")
        {
            add(at("cancellation_policy"),
                "cancellation_policy is only supported for start_child_workflow, schedule_activity or prepared local Activity commands.".into());
        }
        if has_value(command, "non_retryable") && !matches!(kind, "fail_workflow" | "fail_update" | "record_local_activity") {
            add(at("non_retryable"), "non_retryable is only supported for fail_workflow and fail_update commands.".into());
        }
        if has_value(command, "exception") && kind != "fail_workflow" {
            add(at("exception"), "exception is only supported for fail_workflow commands.".into());
        }
        for field in ["failed_step_sequence", "failed_activity_execution_id"] {
            if has_value(command, field) && kind != "fail_workflow" {
                add(at(field), format!("{field} is only supported for fail_workflow commands."));
            }
        }
        if kind == "fail_workflow" && has_value(command, "failed_step_sequence") != has_value(command, "failed_activity_execution_id") {
            add(at("failed_step_sequence"),
                "Uncaught activity failure identity requires both failed_step_sequence and failed_activity_execution_id.".into());
        }
        if matches!(kind, "schedule_activity" | "record_local_activity" | "prepare_local_activity") {
            // `validateActivityTimeoutEnvelope`.
            let (start, queue, close, heartbeat) = (int(command, "start_to_close_timeout"), int(command, "schedule_to_start_timeout"),
                int(command, "schedule_to_close_timeout"), int(command, "heartbeat_timeout"));
            if let (Some(heartbeat), Some(start)) = (heartbeat, start) && heartbeat > start {
                add(at("heartbeat_timeout"), "heartbeat_timeout cannot exceed start_to_close_timeout.".into());
            }
            if let (Some(start), Some(close)) = (start, close) && start > close {
                add(at("start_to_close_timeout"), "start_to_close_timeout cannot exceed schedule_to_close_timeout.".into());
            }
            if let (Some(queue), Some(close)) = (queue, close) && queue > close {
                add(at("schedule_to_start_timeout"), "schedule_to_start_timeout cannot exceed schedule_to_close_timeout.".into());
            }
        }
        if kind == "start_child_workflow"
            && let (Some(execution), Some(run)) = (int(command, "execution_timeout_seconds"), int(command, "run_timeout_seconds"))
            && run > execution
        {
            add(at("run_timeout_seconds"), "run_timeout_seconds cannot exceed execution_timeout_seconds.".into());
        }
        // Server #1201: a child opts in under the start's admission rules.
        if kind == "start_child_workflow"
            && let Some(allowance) = int(command, "timeout_cleanup_seconds")
            && let Some(message) = super::timeout_cleanup::admission_error(allowance,
                int(command, "execution_timeout_seconds"), int(command, "run_timeout_seconds"))
        {
            add(at("timeout_cleanup_seconds"), message);
        }
    }
    found
}

/// `WorkflowCommandNormalizer::FIELD_SCOPES`: each field, the commands it
/// applies to, and the guidance PHP gives elsewhere.
const FIELD_SCOPES: &[(&str, &[&str], &str)] = &[
    ("retry_policy", &["schedule_activity", "record_local_activity", "start_child_workflow"],
        "Configure activity retries on a schedule_activity command, or child workflow retries on a start_child_workflow command. Workflow failure itself is non-retryable, and SDK HTTP transport retry is a client concern that does not appear in the workflow task command stream."),
    ("start_to_close_timeout", &["schedule_activity", "record_local_activity"],
        "start_to_close_timeout limits one activity attempt and only applies to a schedule_activity command."),
    ("schedule_to_start_timeout", &["schedule_activity"],
        "schedule_to_start_timeout limits queue wait before an activity attempt starts and only applies to a schedule_activity command."),
    ("schedule_to_close_timeout", &["schedule_activity", "record_local_activity"],
        "schedule_to_close_timeout limits the entire activity execution including retries and only applies to a schedule_activity command."),
    ("heartbeat_timeout", &["schedule_activity", "record_local_activity"],
        "heartbeat_timeout limits the gap between activity heartbeats and only applies to a schedule_activity command."),
    ("worker_session", &["schedule_activity"],
        "worker_session pins a sequence of activity attempts to one worker and only applies to a schedule_activity command."),
    ("execution_timeout_seconds", &["start_child_workflow"],
        "execution_timeout_seconds limits the entire child workflow execution and only applies to a start_child_workflow command."),
    ("run_timeout_seconds", &["start_child_workflow"],
        "run_timeout_seconds limits one child workflow run and only applies to a start_child_workflow command."),
    ("non_retryable", &["fail_workflow", "fail_update", "record_local_activity"],
        "non_retryable marks a workflow, update, or recorded local-activity failure as non-retryable. Durable activity non-retryable error types belong inside the schedule_activity retry_policy.non_retryable_error_types list."),
    ("failure_details", &["record_local_activity"],
        "failure_details carries a terminal local activity failure envelope and only applies to a record_local_activity command."),
    ("timeout_kind", &["record_local_activity"],
        "timeout_kind identifies the bounded timeout that ended a recorded local activity and only applies to a record_local_activity command."),
    ("exception", &["fail_workflow"],
        "exception carries the structured terminal workflow failure payload and only applies to a fail_workflow command."),
    ("failed_step_sequence", &["fail_workflow"],
        "failed_step_sequence identifies an uncaught activity failure and only applies to a fail_workflow command."),
    ("failed_activity_execution_id", &["fail_workflow"],
        "failed_activity_execution_id identifies an uncaught activity failure and only applies to a fail_workflow command."),
    ("await", &["start_child_workflow"],
        "await chooses whether a child start gives the parent its next turn when the start commits (started) or when the child resolves (result) and only applies to a start_child_workflow command."),
    ("parent_close_policy", &["start_child_workflow"],
        "parent_close_policy declares how a child workflow reacts when its parent closes and only applies to a start_child_workflow command."),
    ("cancellation_policy", &["start_child_workflow", "schedule_activity"],
        "cancellation_policy declares how an awaiting workflow handles child or remote activity cancellation. Explicit activity policies require protocol 1.20 and a cooperative claim; abandon also requires a finite schedule_to_close_timeout and keeps the activity running after the run's cooperative cancellation closes it."),
    ("cancellation_scope_id", &["schedule_activity", "start_timer", "start_child_workflow", "open_signal_wait", "open_condition_wait"],
        "cancellation_scope_id records activity, timer, child or wait membership and requires candidate protocol 1.20."),
    ("cancellation_cleanup", &["start_timer"],
        "Shielded scoped timers require the original scope, request and delivery identities under candidate protocol 1.20."),
    ("delay_seconds", &["start_timer"], "delay_seconds is the timer delay and only applies to a start_timer command."),
    ("timeout_seconds", &["open_condition_wait", "open_signal_wait"],
        "timeout_seconds only applies to open_condition_wait or open_signal_wait. For activities use start_to_close_timeout / schedule_to_start_timeout / schedule_to_close_timeout / heartbeat_timeout; for child workflows use execution_timeout_seconds / run_timeout_seconds."),
    ("payload_codec", &["complete_workflow", "schedule_activity", "start_child_workflow", "continue_as_new", "complete_update",
        "record_side_effect", "record_local_activity", "start_service_operation"],
        "payload_codec identifies the codec used for command payload bytes and only applies to commands that carry result, arguments, or request_payload bytes."),
    ("entries", &["upsert_memo"], "entries contains the non-indexed memo patch and only applies to an upsert_memo command."),
];

/// `assertCommandFieldScope`: each field this command type does not take.
pub(super) fn field_scope_errors(index: usize, command: &Value) -> Vec<(String, Vec<String>)> {
    let Some(kind) = command.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (field, allowed, guidance) in FIELD_SCOPES {
        // A marker's wire shape is frozen; PHP drops its payload codec.
        if !has_value(command, field) || allowed.contains(&kind) || kind == "record_version_marker" && *field == "payload_codec" {
            continue;
        }
        found.push((format!("commands.{index}.{field}"),
            vec![format!("Workflow task command field [{field}] is not valid on a {kind} command. {guidance}")]));
    }
    found
}

/// The command normalizer's per-command checks native shares with PHP:
/// `assertCommandFieldScope`, then the timer, version marker and wait rules.
/// PHP collects these across the batch; native stops at the first command.
pub(super) fn normalizer_checks(index: usize, command: &Value) -> Result<()> {
    let Some(kind) = command.get("type").and_then(Value::as_str) else {
        return Ok(());
    };
    let mut found = field_scope_errors(index, command);
    let whole = |field: &str| command.get(field).and_then(Value::as_i64);
    match kind {
        "start_timer" if !whole("delay_seconds").is_some_and(|delay| delay >= 0) => found.push((
            format!("commands.{index}.delay_seconds"),
            vec!["Start timer commands require a non-negative integer delay_seconds.".into()],
        )),
        "open_signal_wait" | "open_condition_wait"
            if has_value(command, "timeout_seconds") && !whole("timeout_seconds").is_some_and(|seconds| seconds >= 0) =>
        {
            let wait = if kind == "open_signal_wait" { "signal" } else { "condition" };
            found.push((format!("commands.{index}.timeout_seconds"),
                vec![format!("Open {wait} wait timeout_seconds must be a non-negative integer when provided.")]));
        }
        // A child's type and queue are also stored on its call row,
        // varchar(191) (Server #607); the shared rules only bound them at 255.
        "start_child_workflow" => {
            for field in ["workflow_type", "queue"] {
                if command.get(field).and_then(Value::as_str).is_some_and(|name| name.chars().count() > 191) {
                    found.push((format!("commands.{index}.{field}"),
                        vec![format!("The commands.{index}.{field} field must not be greater than 191 characters.")]));
                }
            }
        }
        // A workflow failure's structured class is stored as
        // workflow_failures.exception_class, varchar(255) (Server #607).
        "fail_workflow"
            if command.get("exception").and_then(|exception| exception.get("class")).and_then(Value::as_str)
                .is_some_and(|class| class.chars().count() > 255) =>
        {
            found.push((format!("commands.{index}.exception.class"),
                vec![format!("The commands.{index}.exception.class field must not be greater than 255 characters.")]));
        }
        "record_version_marker" => {
            let mut messages = Vec::new();
            if !command.get("change_id").and_then(Value::as_str).is_some_and(|id| !id.trim().is_empty()) {
                messages.push("change_id is required".to_owned());
            }
            for field in ["version", "min_supported", "max_supported"] {
                if whole(field).is_none() {
                    messages.push(format!("{field} must be an integer"));
                }
            }
            if !messages.is_empty() {
                found.push((format!("commands.{index}"), messages));
            }
        }
        _ => {}
    }
    match failure(found) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// `WorkflowCommandNormalizer::optionalParallelMetadata`'s refusal for a
/// leaf command: incomplete top-level metadata or path, an invalid path
/// entry, or an innermost entry that differs from the top level.
fn parallel_metadata_error(index: usize, kind: &str, command: &Value) -> Option<(String, Vec<String>)> {
    let leaf = match kind {
        "schedule_activity" => "activity",
        "start_timer" => "timer",
        "start_child_workflow" => "child",
        "open_condition_wait" => "condition",
        "open_signal_wait" => "signal",
        _ => return None,
    };
    if !PARALLEL_FIELDS.iter().any(|field| command.get(*field).is_some()) {
        return None;
    }
    let refuse = |field: String, message: &str| Some((field, vec![message.to_owned()]));
    let top = parallel_entry(command, leaf);
    let path = command.get("parallel_group_path").and_then(Value::as_array).filter(|path| !path.is_empty());
    let (Some(top), Some(path)) = (top, path) else {
        return refuse(format!("commands.{index}.parallel_group_path"),
            "Parallel workflow commands require complete top-level metadata and a non-empty group path.");
    };
    let mut innermost = None;
    for (position, entry) in path.iter().enumerate() {
        innermost = parallel_entry(entry, leaf);
        if innermost.is_none() {
            return refuse(format!("commands.{index}.parallel_group_path.{position}"),
                "Each parallel group path entry must contain valid identity, kind, base, size, and index fields.");
        }
    }
    (innermost != Some(top)).then(|| (format!("commands.{index}.parallel_group_path"),
        vec!["The innermost parallel group path entry must match the top-level parallel metadata.".to_owned()]))
}

/// The entry's fields, or `None` when one is invalid. A group's size is bounded by the command batch size.
fn parallel_entry(value: &Value, leaf: &str) -> Option<Vec<(&'static str, Value)>> {
    let text = |field: &str| value.get(field).and_then(Value::as_str);
    let int = |field: &str| value.get(field).and_then(Value::as_i64);
    let id = text("parallel_group_id").filter(|id| !id.is_empty())?;
    let kind = text("parallel_group_kind").filter(|kind| *kind == leaf || *kind == "mixed")?;
    let base = int("parallel_group_base_sequence").filter(|base| *base >= 1)?;
    let size = int("parallel_group_size").filter(|size| (1..=super::memo_limits::COMMAND_BATCH_SIZE).contains(size))?;
    let index = int("parallel_group_index").filter(|index| (0..size).contains(index))?;
    let mode = match value.get("parallel_group_mode") {
        None | Some(Value::Null) => "all",
        Some(mode) => mode.as_str().filter(|mode| matches!(*mode, "all" | "select"))?,
    };
    let prefix = match (mode, kind) {
        ("select", _) => "select-calls",
        (_, "activity") => "parallel-activities",
        (_, "child") => "parallel-children",
        (_, "timer") => "parallel-timers",
        _ => "parallel-calls",
    };
    if id != format!("{prefix}:{base}:{size}") {
        return None;
    }
    let mut entry = vec![("parallel_group_id", json!(id)), ("parallel_group_kind", json!(kind))];
    if mode == "select" {
        let key = value.get("selection_member_key")
            .filter(|key| key.as_str().is_some_and(|key| !key.is_empty()) || key.as_i64().is_some_and(|key| key >= 0))?;
        let member_index = int("selection_member_index").filter(|index| *index >= 0)?;
        let end = base.checked_add(size)?;
        let member_base = int("selection_member_base_sequence").filter(|member| (base..end).contains(member))?;
        let member_size = int("selection_member_size")
            .filter(|member| *member >= 1 && member_base.checked_add(*member).is_some_and(|last| last <= end))?;
        let member_kind = text("selection_member_kind")
            .filter(|kind| matches!(*kind, "activity" | "child" | "timer" | "signal" | "condition" | "group"))?;
        entry.extend([("parallel_group_mode", json!("select")), ("parallel_group_base_sequence", json!(base)),
            ("parallel_group_size", json!(size)), ("parallel_group_index", json!(index)),
            ("selection_member_key", key.clone()), ("selection_member_index", json!(member_index)),
            ("selection_member_base_sequence", json!(member_base)), ("selection_member_size", json!(member_size)),
            ("selection_member_kind", json!(member_kind))]);
    } else {
        entry.extend([("parallel_group_base_sequence", json!(base)), ("parallel_group_size", json!(size)),
            ("parallel_group_index", json!(index))]);
    }
    // .github#232: an all-group frame may name one version 1 failure policy.
    // It is part of the entry, so the innermost frame and the flattened
    // fields must agree on it, including on its absence.
    if let Some(policy) = value.get("parallel_group_policy") {
        let policy = policy.as_str()
            .filter(|policy| mode == "all" && super::worker_admission::GROUP_POLICIES.contains(policy))?;
        entry.push(("parallel_group_policy", json!(policy)));
    }
    Some(entry)
}

/// The payload fields whose bare string PHP's normalizer takes as the blob
/// itself, in the run's codec (`resolveCommandPayloadWithCodec`).
const BLOB_FIELDS: &[(&str, &str)] = &[
    ("complete_workflow", "result"),
    ("schedule_activity", "arguments"),
    ("start_child_workflow", "arguments"),
    ("continue_as_new", "arguments"),
    ("complete_update", "result"),
    // The Python SDK sends a request as a string (Server #1746).
    ("start_service_operation", "request_payload"),
];

/// The fields `WorkflowCommandNormalizer::normalize` reads for each command
/// type native runs. PHP ignores any other field, apart from the ones its
/// scope checks refuse on the wrong command.
const READS: &[(&str, &[&str])] = &[
    ("complete_workflow", &["result", "payload_codec"]),
    // `failure` carries Server #1201's interruption marker.
    ("fail_workflow", &["message", "exception_class", "exception_type", "non_retryable", "exception",
        "failed_step_sequence", "failed_activity_execution_id", "failure"]),
    ("schedule_activity", &["activity_type", "arguments", "payload_codec", "connection", "queue", "retry_policy",
        "start_to_close_timeout", "schedule_to_start_timeout", "schedule_to_close_timeout", "heartbeat_timeout",
        "cancellation_policy", "worker_session"]),
    ("start_timer", &["delay_seconds", "cancellation_cleanup"]),
    (super::selection_cancellation::COMMAND, super::selection_cancellation::FIELDS),
    ("start_child_workflow", &["workflow_type", "workflow_id", "arguments", "payload_codec", "connection", "queue", "retry_policy",
        "execution_timeout_seconds", "run_timeout_seconds", "timeout_cleanup_seconds", "parent_close_policy", "cancellation_policy", "await"]),
    ("continue_as_new", &["arguments", "payload_codec", "workflow_type", "queue", "target_build"]),
    ("complete_update", &["update_id", "result", "payload_codec"]),
    ("fail_update", &["update_id", "message", "exception_class", "exception_type", "non_retryable"]),
    // PHP's WorkflowStreamCommandProcessor took the directive out before
    // its normalizer ran and applied it after the completion; native keeps
    // it on the command and applies it in the completion (Server #1870).
    ("record_side_effect", &["result", "payload_codec", "workflow_stream"]),
    ("record_version_marker", &["change_id", "version", "min_supported", "max_supported"]),
    ("upsert_search_attributes", &["attributes", "attribute_types"]),
    ("upsert_memo", &["entries"]),
    ("open_condition_wait", &["condition_key", "condition_definition_fingerprint", "condition_wait_occurrence_id", "timeout_seconds",
        "deadline_policy", "condition_wait_timeout_budget_seconds",
        super::wait_timeouts::CONDITION_INPUT_ORDER_FIELD, super::condition_resolution_clock::POLICY]),
    ("open_signal_wait", &["signal_name", "timeout_seconds"]),
    (super::wait_timeouts::RESOLVE_CONDITION_WAIT, &["condition_wait_id", "satisfied", "input_receipt_sequence", "competing_resolution_event_id"]),
];

/// `parallelMetadataValidationRules`' fields, read for the leaf commands.
/// Native also reads the version 1 failure policy, which must reach its checks
/// instead of being dropped as an ignored field.
pub(super) const PARALLEL_FIELDS: &[&str] = &["parallel_group_id", "parallel_group_kind", "parallel_group_mode",
    "parallel_group_base_sequence", "parallel_group_size", "parallel_group_index", "selection_member_key",
    "selection_member_index", "selection_member_base_sequence", "selection_member_size", "selection_member_kind",
    "parallel_group_path", "parallel_group_policy"];
const PARALLEL_LEAVES: &[&str] = &["schedule_activity", "start_timer", "start_child_workflow", "open_condition_wait", "open_signal_wait"];

/// Fields a scope check refuses on the wrong command, so they must reach it.
const SCOPED_FIELDS: &[&str] = &["retry_policy", "start_to_close_timeout", "schedule_to_start_timeout", "schedule_to_close_timeout",
    "heartbeat_timeout", "worker_session", "execution_timeout_seconds", "run_timeout_seconds", "timeout_cleanup_seconds", "cancellation_policy",
    "non_retryable", "exception", "failed_step_sequence", "failed_activity_execution_id", "timeout_kind",
    "parent_close_policy", "cancellation_scope_id", "cancellation_cleanup", "delay_seconds", "timeout_seconds",
    "payload_codec", "entries", "principal_subject", "principal_method", "principal_roles", "principal_tenant",
    "principal_claims", "await"];

/// `optionalRetryPolicy` reads these keys and ignores the rest.
const RETRY_POLICY_FIELDS: &[&str] = &["max_attempts", "backoff_seconds", "non_retryable_error_types"];

/// Drops what PHP ignores before native's own field checks: on a command
/// type native runs, a field PHP's normalizer neither reads nor scope-checks,
/// and an unknown retry policy key. A field PHP reads stays, so native still
/// refuses one it cannot run.
fn ignored_fields(command: &mut Value) {
    let Some(kind) = command.get("type").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    let Some((_, reads)) = READS.iter().find(|(owner, _)| *owner == kind) else {
        return;
    };
    let Some(fields) = command.as_object_mut() else {
        return;
    };
    let parallel = PARALLEL_LEAVES.contains(&kind.as_str());
    fields.retain(|field, value| {
        field == "type"
            || reads.contains(&field.as_str())
            || parallel && PARALLEL_FIELDS.contains(&field.as_str())
            || SCOPED_FIELDS.contains(&field.as_str()) && !value.is_null()
    });
    if let Some(Value::Object(policy)) = fields.get_mut("retry_policy") {
        policy.retain(|key, _| RETRY_POLICY_FIELDS.contains(&key.as_str()));
    }
}

/// Gives each payload the envelope form native applies, as PHP's normalizer
/// reads it: a bare string is an Avro blob, an empty one is no payload, and
/// continue-as-new arguments that are plain values are no arguments, so the
/// run continues with its own. Runs after the payload checks, which name the
/// field as the worker sent it.
pub(super) fn canonical_payloads(mut body: Value) -> Result<Value> {
    let Some(commands) = body["commands"].as_array_mut() else {
        return Ok(body);
    };
    for (index, command) in commands.iter_mut().enumerate() {
        ignored_fields(command);
        let Some(kind) = command["type"].as_str().map(str::to_owned) else {
            continue;
        };
        let avro = command.get("payload_codec").is_none_or(|codec| codec.is_null() || codec == "avro");
        for (_, field) in BLOB_FIELDS.iter().filter(|(owner, _)| *owner == kind) {
            match command.get(*field) {
                Some(Value::String(blob)) if blob.is_empty() => command[*field] = Value::Null,
                Some(Value::String(blob)) if avro => command[*field] = serde_json::json!({"codec":"avro","blob":blob}),
                _ => {}
            }
        }
        if matches!(kind.as_str(), "continue_as_new" | "start_child_workflow") {
            match command.get("arguments") {
                Some(Value::Array(_)) => command["arguments"] = Value::Null,
                Some(Value::Object(fields)) if !fields.contains_key("codec") => command["arguments"] = Value::Null,
                Some(Value::Number(_) | Value::Bool(_)) => {
                    return Err(super::command_payloads::invalid(
                        &format!("commands.{index}.arguments"),
                        "Workflow task command field [arguments] must be a string or a payload envelope when provided.",
                    ));
                }
                _ => {}
            }
        }
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn refusal(body: Value) -> Value {
        match checked(body, None) {
            Err(super::super::RuntimeError::Protocol { response, .. }) => response,
            other => panic!("{other:?}"),
        }
    }

    fn base(commands: Value) -> Value {
        json!({"lease_owner":"w","workflow_task_attempt":1,"commands":commands})
    }

    #[test]
    fn errors_follow_rule_order_names_and_chunks() {
        let response = refusal(base(json!([{"type":"schedule_activity","attempts":[{}, {"attempt_number":0,"outcome":"x",
            "heartbeats":[{"elapsed_ms":-1,"details":"x"}]}]}])));
        assert_eq!(response["message"], "The commands.0.attempts.0.attempt_number field is required. (and 5 more errors)");
        assert_eq!(response["errors"]["commands.0.attempts.1.outcome"], json!(["The selected commands.0.attempts.1.outcome is invalid."]));
        let response = refusal(json!({"lease_owner":"w","workflow_task_attempt":1,"commands":[{"type":"start_timer","delay_seconds":1}],
            "sticky_cache":{"worker_id":"w"}}));
        assert_eq!(response["message"], "The sticky cache.workflow id field is required when sticky cache is present. (and 3 more errors)");
        let response = refusal(base(json!([{"type":"start_timer","delay_seconds":1,"cancellation_cleanup":{"scope_id":"a"}}])));
        assert_eq!(response["errors"]["commands.0.cancellation_cleanup.request_id"],
            json!(["The commands.0.cancellation_cleanup.request_id field is required when commands.0.cancellation_cleanup is present."]));
        let response = refusal(base(json!([{"type":"start_timer","delay_seconds":1,"cancellation_cleanup":
            {"scope_id":"a","request_id":"b","delivery_history_event_id":"c","extra":1}}])));
        assert_eq!(response["message"], "The commands.0.cancellation_cleanup field must be an object with only: scope_id, request_id, delivery_history_event_id.");
        let response = refusal(base(json!([{"type":"start_timer","delay_seconds":1,"cancellation_scope_id":null}])));
        assert_eq!(response["errors"]["commands.0.cancellation_scope_id"], 
            json!(["The commands.0.cancellation_scope_id field must be a string."]));
        let response = refusal(base(json!([{"type":"complete_workflow","principal_subject":"x","principal_roles":null}])));
        assert_eq!(response["message"], "The commands.0.principal_subject field is prohibited.");
        // The errors follow the order of the rules, then that of the commands.
        let mut commands = vec![json!({"type":"record_side_effect"}); 30];
        commands[3]["member_index"] = json!(-1);
        commands[26] = json!({"type":5});
        commands[29] = json!({"type":"start_timer","delay_seconds":-1});
        let response = refusal(base(Value::Array(commands)));
        assert_eq!(response["message"], "The commands.26.type field must be a string. (and 2 more errors)");
        assert_eq!(refusal(base(json!([])))["message"], "The commands field is required.");
        assert_eq!(refusal(base(json!(["x"])))["message"], "The commands.0.type field is required.");
        assert_eq!(refusal(json!({"workflow_task_attempt":"x","commands":[{"type":"a"}]}))["message"],
            "The lease owner field is required. (and 1 more error)");
        // Server #774: a workflow stream's producer controls are bounded.
        let stream = |field: &str, value: i64| base(json!([{"type":"record_side_effect","workflow_stream":{"operation":"append",
            "stream_name":"tokens","command_identity":"c","command_ordinal":0,field:value}}]));
        assert_eq!(refusal(stream("max_pending_items", 10_001))["errors"]["commands.0.workflow_stream.max_pending_items"],
            json!(["The commands.0.workflow_stream.max_pending_items field must not be greater than 10000."]));
        assert_eq!(refusal(stream("retention_seconds", 2_592_001))["errors"]["commands.0.workflow_stream.retention_seconds"],
            json!(["The commands.0.workflow_stream.retention_seconds field must not be greater than 2592000."]));
        assert!(checked(stream("max_pending_items", 10_000), None).is_ok());
        assert!(checked(stream("retention_seconds", 2_592_000), None).is_ok());
    }

    /// Server #607: a name a command writes is bounded by its column, in
    /// characters, so a long name is a typed 422 rather than a database error.
    #[test]
    fn command_names_are_bounded_by_their_columns() {
        for (kind, field, most) in [("schedule_activity", "activity_type", 191), ("schedule_activity", "queue", 255),
            ("schedule_activity", "connection", 255), ("start_child_workflow", "workflow_type", 255),
            ("continue_as_new", "workflow_type", 255), ("open_signal_wait", "signal_name", 191),
            ("open_condition_wait", "condition_key", 191), ("open_condition_wait", "condition_definition_fingerprint", 191)] {
            let command = |length: usize| base(json!([{"type": kind, field: "é".repeat(length)}]));
            assert_eq!(refusal(command(most + 1))["errors"][format!("commands.0.{field}")],
                json!([format!("The commands.0.{field} field must not be greater than {most} characters.")]), "{kind} {field}");
            // The bound counts characters, as the columns do, not bytes.
            assert!(checked(command(most), None).is_ok(), "{kind} {field} at {most}");
        }
        // A child's type and queue are also stored on its varchar(191) call row.
        for field in ["workflow_type", "queue"] {
            let child = |length: usize| {
                let mut command = json!({"type": "start_child_workflow", "workflow_type": "c", "queue": "q"});
                command[field] = json!("n".repeat(length));
                command
            };
            let error = format!("{:?}", normalizer_checks(2, &child(192)).unwrap_err());
            assert!(error.contains(&format!("The commands.2.{field} field must not be greater than 191 characters.")), "{error}");
            assert!(normalizer_checks(2, &child(191)).is_ok());
        }
        let activity = json!({"type": "schedule_activity", "activity_type": "a", "queue": "q".repeat(255)});
        assert!(normalizer_checks(0, &activity).is_ok());
        // A failure's class is stored in a varchar(255) column.
        for (kind, field) in [("fail_workflow", "exception_class"), ("fail_update", "exception_class"),
            ("fail_update", "exception_type"), ("record_local_activity", "exception_type")] {
            let command = |length: usize| base(json!([{"type": kind, field: "é".repeat(length)}]));
            assert_eq!(refusal(command(256))["errors"][format!("commands.0.{field}")],
                json!([format!("The commands.0.{field} field must not be greater than 255 characters.")]), "{kind} {field}");
            assert!(checked(command(255), None).is_ok(), "{kind} {field} at 255");
        }
        let failure = |length: usize| json!({"type": "fail_workflow", "message": "m", "exception": {"class": "é".repeat(length)}});
        let error = format!("{:?}", normalizer_checks(1, &failure(256)).unwrap_err());
        assert!(error.contains("The commands.1.exception.class field must not be greater than 255 characters."), "{error}");
        assert!(normalizer_checks(1, &failure(255)).is_ok());
        // A non-string class keeps its existing fallback.
        assert!(normalizer_checks(1, &json!({"type": "fail_workflow", "message": "m", "exception": {"class": 5}})).is_ok());
    }

    #[test]
    fn a_number_as_text_or_with_a_fraction_is_refused() {
        for (command, field) in [(json!({"type":"start_timer","delay_seconds":"7"}), "delay_seconds"),
            (json!({"type":"start_timer","delay_seconds":5.0}), "delay_seconds"),
            (json!({"type":"schedule_activity","heartbeat_timeout":"10"}), "heartbeat_timeout"),
            (json!({"type":"schedule_activity","retry_policy":{"max_attempts":"3"}}), "retry_policy.max_attempts"),
            (json!({"type":"schedule_activity","retry_policy":{"backoff_seconds":["1",2]}}), "retry_policy.backoff_seconds.0"),
            (json!({"type":"schedule_activity","worker_session":{"ttl_seconds":"30"}}), "worker_session.ttl_seconds")]
        {
            assert_eq!(refusal(base(json!([command])))["errors"], json!({format!("commands.0.{field}"):
                [format!("The commands.0.{field} field must be an integer.")]}));
        }
    }
}
