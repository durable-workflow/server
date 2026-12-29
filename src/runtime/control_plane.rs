//! Shared response metadata for qualified reads and admission refusals.
use axum::extract::{FromRequestParts, Path, Request};
use serde_json::{Value, json};
use std::collections::HashMap;

pub(super) enum Operation<'a> {
    Start,
    List,
    VersionUsage,
    ListRuns,
    Describe,
    DescribeRun,
    Observe,
    History,
    Cancel,
    Terminate,
    Archive,
    Redrive,
    Repair,
    Debug,
    Update(&'a str),
    Signal(&'a str),
    /// Server #1133: native's atomic signal-with-start intake.
    SignalWithStart(&'a str),
    Query(&'a str),
    ImportEmbeddedV2,
    ImportHistoryV3,
}

impl Operation<'_> {
    pub(super) fn refusal(
        self,
        error: super::RuntimeError,
        workflow_id: &str,
        run_id: Option<&str>,
    ) -> super::RuntimeError {
        let (status, mut body) = match error {
            // A typed external payload error gets the route's envelope once,
            // from the guard.
            super::RuntimeError::Protocol { ref response, .. }
                if response["schema"] == super::external_transport::TYPED_SCHEMA =>
            {
                return error;
            }
            super::RuntimeError::Refused { status, reason }
                if status == axum::http::StatusCode::NOT_FOUND
                    && matches!(reason, "instance_not_found" | "run_not_found") =>
            {
                (
                    status,
                    json!({"reason":reason,"message":if reason == "run_not_found" {
                    "Workflow run not found."
                } else { "Workflow not found." },"workflow_id":workflow_id}),
                )
            }
            super::RuntimeError::Refused { status, reason }
                if matches!(self, Self::Signal(_) | Self::Query(_))
                    && reason == "historical_run_command_rejected" =>
            {
                (
                    status,
                    json!({"reason":reason,"workflow_id":workflow_id,"target_scope":"run",
                    "message":"Commands cannot target historical runs. Use the instance-level endpoint to command the current run, or omit the run ID."}),
                )
            }
            // PHP names the workflow on every command validation failure.
            super::RuntimeError::Protocol { status, mut response }
                if matches!(self, Self::Signal(_) | Self::SignalWithStart(_) | Self::Query(_) | Self::Update(_))
                    && response["reason"] == "validation_failed" =>
            {
                if response.get("workflow_id").is_none() {
                    response["workflow_id"] = json!(workflow_id);
                }
                (status, response)
            }
            super::RuntimeError::Protocol { status, mut response } if matches!(self, Self::Cancel) => {
                if response.get("workflow_id").is_none() {
                    response["workflow_id"] = json!(workflow_id);
                }
                (status, response)
            }
            super::RuntimeError::Refused { status, reason } if matches!(self, Self::Cancel) => {
                let message = match reason {
                    "invalid_cleanup_timeout" => "cleanup_timeout_seconds must be a whole number from 1 to 3600.",
                    "invalid_cancellation_reason" => "The reason must be text of at most 1000 characters.",
                    other => other,
                };
                (status, json!({"reason":reason,"message":message,"workflow_id":workflow_id}))
            }
            super::RuntimeError::Protocol { status, response }
                if matches!(self, Self::Signal(_) | Self::SignalWithStart(_) | Self::Query(_)) =>
            {
                (status, response)
            }
            super::RuntimeError::Protocol { status, response }
                if matches!(self, Self::Start)
                    && matches!(
                        response["reason"].as_str(),
                        Some("workflow_id_reserved_in_namespace" | "validation_failed")
                    ) =>
            {
                (status, response)
            }
            other
                if matches!(self, Self::Describe | Self::History | Self::Debug)
                    && matches!(
                        other,
                        super::RuntimeError::Json(_)
                            | super::RuntimeError::Database(
                                sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_)
                            )
                    ) =>
            {
                eprintln!("{}", json!({"event": "workflow_history_unreadable", "workflow_id": workflow_id, "run_id": run_id, "error": other.bounded()}));
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    json!({
                        "reason": "workflow_history_unreadable",
                        "message": "The workflow run's stored history can't be read.",
                        "workflow_id": workflow_id,
                    }),
                )
            }
            other => return other,
        };
        if let Some(run_id) = run_id {
            body["run_id"] = json!(run_id);
        }
        super::RuntimeError::Protocol {
            status,
            response: self.response(body),
        }
    }

    pub(super) fn response(self, mut body: Value) -> Value {
        let (operation, required, success): (&str, &[&str], &[&str]) = match self {
            Self::Start => ("start", &[], &["workflow_id", "outcome"]),
            Self::List => ("list", &[], &[]),
            Self::VersionUsage => ("version_usage", &[], &[]),
            Self::ListRuns => ("list_runs", &["workflow_id"], &[]),
            Self::Describe => ("describe", &["workflow_id"], &[]),
            Self::DescribeRun => ("describe_run", &["workflow_id"], &["run_id"]),
            Self::Observe => (
                "observe_workflow",
                &["workflow_id"],
                &[
                    "run_id",
                    "read_mode",
                    "observed_at",
                    "current_waits",
                    "parents",
                    "children",
                    "recent_failures",
                    "history",
                ],
            ),
            Self::History => ("history", &["workflow_id", "run_id"], &["next_page_token"]),
            Self::Cancel => ("cancel", &["workflow_id"], &["outcome"]),
            Self::Terminate => ("terminate", &["workflow_id"], &["outcome"]),
            Self::Archive => ("archive", &["workflow_id"], &["outcome"]),
            Self::Redrive => ("redrive", &["workflow_id", "continued_from_run_id"], &["run_id", "resume_step_sequence", "outcome"]),
            Self::Repair => ("repair", &["workflow_id"], &["outcome"]),
            Self::Debug => ("debug_workflow", &["workflow_id"], &["run_id", "diagnostic_status"]),
            Self::Update(_) => (
                "update",
                &["workflow_id", "operation_name", "operation_name_field"],
                &["outcome"],
            ),
            Self::Query(_) => (
                "query",
                &["workflow_id", "operation_name", "operation_name_field"],
                &["result", "result_envelope"],
            ),
            Self::Signal(_) => (
                "signal",
                &["workflow_id", "operation_name", "operation_name_field"],
                &["outcome"],
            ),
            Self::SignalWithStart(_) => (
                "signal_with_start",
                &["workflow_id", "operation_name", "operation_name_field"],
                &["run_id", "outcome", "start_outcome"],
            ),
            // PHP defines no contract for the import, so its defaults apply.
            Self::ImportEmbeddedV2 => ("import_embedded_v2", &[], &[]),
            Self::ImportHistoryV3 => ("import_history_v3", &[], &["status"]),
        };
        let mut metadata = json!({"schema":"durable-workflow.v2.control-plane-response", "version":1,
            "operation":operation, "workflow_id":body.get("workflow_id"),
            "contract":{"schema":"durable-workflow.v2.control-plane-response.contract", "version":1,
                "legacy_field_policy":"reject_non_canonical", "legacy_fields":{"query":"query_name","signal":"signal_name","update":"update_name","wait_policy":"wait_for"},
                "required_fields":required, "success_fields":success}});
        if let Some((fields, reasons)) = self.rejection_contract() {
            metadata["contract"]["rejection_fields"] = words(fields);
            // PHP's redrive contract names no rejection reasons.
            if !reasons.is_empty() {
                metadata["contract"]["rejection_reasons"] = words(reasons);
            }
        }
        match self {
            Self::Update(name) => {
                metadata["operation_name"] = body.get("update_name").cloned().unwrap_or_else(|| json!(name));
                metadata["operation_name_field"] = json!("update_name");
                for field in [
                    "command_id",
                    "target_scope",
                    "result",
                    "result_envelope",
                    "update_id",
                    "update_status",
                    "wait_for",
                    "wait_timed_out",
                    "wait_timeout_seconds",
                ] {
                    if let Some(value) = body.get(field) {
                        metadata[field] = value.clone();
                    }
                }
            }
            Self::Query(name) => {
                metadata["operation_name"] = json!(name);
                metadata["operation_name_field"] = json!("query_name");
            }
            Self::Signal(name) => {
                metadata["operation_name"] = json!(name);
                metadata["operation_name_field"] = json!("signal_name");
                // PHP's ControlPlaneResponseContract::PROJECTED_FIELDS for a signal.
                for field in [
                    "command_id",
                    "target_scope",
                    "command_contract_source",
                    "command_contract_backfill_needed",
                    "command_contract_backfill_available",
                    "declared_signals",
                    "signal_admission",
                ] {
                    if let Some(value) = body.get(field) {
                        metadata[field] = value.clone();
                    }
                }
            }
            Self::SignalWithStart(name) => {
                metadata["operation_name"] = json!(name);
                metadata["operation_name_field"] = json!("signal_name");
                for field in [
                    "command_id",
                    "target_scope",
                    "start_command_id",
                    "start_outcome",
                    "intake_group_id",
                    "command_contract_source",
                    "declared_signals",
                    "signal_admission",
                ] {
                    if let Some(value) = body.get(field) {
                        metadata[field] = value.clone();
                    }
                }
            }
            _ => {}
        }
        // ControlPlaneResponseContract::PROJECTED_FIELDS: each present field.
        for field in [
            "run_id",
            "workflow_type",
            "namespace",
            "business_key",
            "status",
            "status_bucket",
            "run_status",
            "is_terminal",
            "task_queue",
            "run_number",
            "run_count",
            "workflow_count",
            "is_current_run",
            "compatibility",
            "started_at",
            "closed_at",
            "last_progress_at",
            "wait_kind",
            "wait_reason",
            "next_page_token",
            "command_id",
            "command_status",
            "command_source",
            "target_scope",
            "query_name",
            "outcome",
            "reason",
            "rejection_reason",
            "rejection_category",
            "validation_errors",
            "result",
            "result_envelope",
            "update_id",
            "update_status",
            "principal",
            "wait_for",
            "wait_timed_out",
            "wait_timeout_seconds",
            "blocked_reason",
            "message",
            "remediation",
            "execution_owner",
            "identity",
            "command_contract_source",
            "command_contract_backfill_needed",
            "command_contract_backfill_available",
            "declared_signals",
            "signal_admission",
            "diagnostic_status",
            "retryable",
            "error_id",
            "exception",
        ] {
            if let Some(value) = body.get(field) {
                metadata[field] = value.clone();
            }
        }
        body["control_plane"] = metadata;
        body
    }
    /// `ControlPlaneResponseContract`'s rejection fields and reasons, each a
    /// space-separated list.
    fn rejection_contract(&self) -> Option<(&'static str, &'static str)> {
        Some(match self {
            Self::Start => (
                "workflow_id command_status command_source outcome reason rejection_reason message",
                "workflow_id_reserved_in_namespace instance_already_started task_queue_draining \
                 compatibility_blocked structural_limit_exceeded workflow_memo_updates_unavailable \
                 workflow_timeout_storage_range invalid_request v1_projection_read_only",
            ),
            Self::DescribeRun | Self::History => (
                "workflow_id run_id reason message retryable error_id exception",
                "instance_not_found run_not_found workflow_history_unreadable \
                 control_plane_internal_error",
            ),
            Self::Redrive => ("workflow_id continued_from_run_id run_id reason message", ""),
            Self::Cancel => (
                "workflow_id run_id reason message remediation",
                "instance_not_found run_not_found selected_run_not_current run_not_active \
                 invalid_cleanup_timeout cancellation_inventory_exceeds_budget \
                 v1_projection_read_only",
            ),
            Self::Terminate => (
                "workflow_id run_id reason message remediation",
                "instance_not_found run_not_found historical_run_command_rejected run_not_active \
                 v1_projection_read_only",
            ),
            Self::Archive => (
                "workflow_id run_id reason message remediation",
                "instance_not_found historical_run_command_rejected run_not_active \
                 archive_codec_unavailable v1_projection_read_only",
            ),
            Self::Repair => (
                "workflow_id run_id reason message remediation",
                "instance_not_found historical_run_command_rejected run_not_active \
                 invalid_request request_id_conflict v1_projection_read_only",
            ),
            Self::Update(_) => (
                "workflow_id run_id update_id update_name update_status outcome reason \
                 rejection_reason validation_errors retryable message remediation",
                "instance_not_found historical_run_command_rejected contract_pending run_not_active \
                 unknown_update structural_limit_exceeded request_id_conflict request_id_ambiguous \
                 update_validator_rejected update_validator_contract_missing \
                 update_validation_request_id_required update_validation_idempotency_conflict \
                 update_validation_capability_unsupported update_validator_worker_unavailable \
                 update_validator_worker_incompatible update_validator_worker_lost \
                 update_validation_task_not_claimed update_validation_execution_timeout \
                 duplicate_update_validation_completion stale_update_validation_completion \
                 invalid_update_arguments v1_projection_read_only",
            ),
            Self::Query(_) => (
                "workflow_id run_id query_name target_scope result reason message run_status \
                 is_terminal blocked_reason validation_errors",
                "instance_not_found historical_run_command_rejected run_not_active query_history_unavailable \
                 query_not_found rejected_unknown_query invalid_query_arguments workflow_definition_unavailable \
                 query_rejected query_worker_unavailable query_worker_incompatible \
                 query_task_queue_full query_task_queue_unavailable query_task_not_claimed \
                 query_worker_execution_timeout query_worker_timeout query_snapshot_exceeds_budget \
                 query_task_timed_out query_outcome_unavailable query_codec_unavailable \
                 v1_projection_read_only",
            ),
            Self::Signal(_) => (
                "workflow_id run_id signal_name command_status command_source target_scope outcome \
                 reason rejection_reason rejection_category message command_contract_source \
                 command_contract_backfill_needed command_contract_backfill_available \
                 declared_signals signal_admission retryable error_id",
                "instance_not_found historical_run_command_rejected unknown_signal \
                 invalid_signal_arguments run_not_active instance_not_started \
                 selected_run_not_current configured_workflow_type_invalid \
                 structural_limit_exceeded runtime_reserved_signal request_id_conflict \
                 request_id_ambiguous v1_projection_read_only \
                 backend_lock_pressure control_plane_internal_error",
            ),
            Self::SignalWithStart(_) => (
                "workflow_id run_id signal_name command_status command_source target_scope outcome \
                 reason rejection_reason message run_status start_outcome command_contract_source \
                 declared_signals signal_admission validation_errors request_id retained intent_verified \
                 retained_command_id conflict",
                "workflow_id_reserved_in_namespace workflow_type_conflict task_queue_conflict \
                 instance_already_started run_not_active task_queue_draining compatibility_blocked \
                 unknown_signal invalid_signal_name invalid_signal_arguments \
                 structural_limit_exceeded runtime_reserved_signal \
                 request_id_conflict request_id_ambiguous v1_projection_read_only",
            ),
            Self::List | Self::VersionUsage | Self::ListRuns | Self::Describe | Self::Observe | Self::Debug | Self::ImportEmbeddedV2 | Self::ImportHistoryV3 => return None,
        })
    }
}

/// A space-separated list as a JSON array of its words.
fn words(list: &str) -> Value {
    list.split_whitespace().collect::<Vec<_>>().into()
}

pub(super) async fn admission_response(request: Request, mut body: Value) -> Value {
    let path = request.uri().path().to_owned();
    let segments: Vec<_> = path.trim_start_matches('/').split('/').collect();
    let operation = match (request.method().as_str(), segments.as_slice()) {
        ("POST", ["api", "workflows", "import", "embedded-v2"]) => Operation::ImportEmbeddedV2,
        ("POST", ["api", "workflows", "import", "history"]) => Operation::ImportHistoryV3,
        ("POST", ["api", "workflows"]) => Operation::Start,
        ("POST", ["api", "workflows", _, "signal", name])
        | ("POST", ["api", "workflows", _, "runs", _, "signal", name]) => Operation::Signal(name),
        ("POST", ["api", "workflows", _, "signal-with-start", name]) => Operation::SignalWithStart(name),
        ("POST", ["api", "workflows", _, "update", name])
        | ("POST", ["api", "workflows", _, "runs", _, "update", name]) => Operation::Update(name),
        ("POST", ["api", "workflows", _, "query", name])
        | ("POST", ["api", "workflows", _, "runs", _, "query", name]) => Operation::Query(name),
        ("GET", ["api", "workflows"]) => Operation::List,
        ("GET", ["api", "workflow-version-usage"]) => Operation::VersionUsage,
        ("GET", ["api", "workflows", _]) => Operation::Describe,
        ("GET", ["api", "workflows", _, "runs"]) => Operation::ListRuns,
        ("GET", ["api", "workflows", _, "runs", _]) => Operation::DescribeRun,
        ("GET", ["api", "workflows", _, "runs", _, "history"]) => Operation::History,
        ("GET", ["api", "workflows", _, "observation"])
        | ("GET", ["api", "workflows", _, "runs", _, "observation"]) => Operation::Observe,
        ("POST", ["api", "workflows", _, "cancel"])
        | ("POST", ["api", "workflows", _, "runs", _, "cancel"]) => Operation::Cancel,
        ("POST", ["api", "workflows", _, "terminate"])
        | ("POST", ["api", "workflows", _, "runs", _, "terminate"]) => Operation::Terminate,
        ("POST", ["api", "workflows", _, "runs", _, "redrive"]) => Operation::Redrive,
        ("POST", ["api", "workflows", _, "archive"])
        | ("POST", ["api", "workflows", _, "runs", _, "archive"]) => Operation::Archive,
        ("POST", ["api", "workflows", _, "repair"])
        | ("POST", ["api", "workflows", _, "runs", _, "repair"]) => Operation::Repair,
        ("GET", ["api", "workflows", _, "debug"])
        | ("GET", ["api", "workflows", _, "runs", _, "debug"]) => Operation::Debug,
        // Additional control-plane operations require their own shared contracts.
        _ => return body,
    };
    let (mut parts, _) = request.into_parts();
    if let Ok(Path(parameters)) =
        Path::<HashMap<String, String>>::from_request_parts(&mut parts, &()).await
    {
        for field in ["workflow_id", "run_id"] {
            if let Some(value) = parameters.get(field) {
                body[field] = json!(value);
            }
        }
    }
    operation.response(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reasons(operation: Operation<'_>) -> Vec<String> {
        operation
            .response(json!({"workflow_id": "wf-contract"}))["control_plane"]["contract"]
            ["rejection_reasons"]
            .as_array()
            .expect("rejection_reasons array")
            .iter()
            .map(|value| value.as_str().expect("reason string").to_owned())
            .collect()
    }

    #[test]
    fn control_plane_contracts_list_every_returned_rejection_reason() {
        for (operation, required) in [
            (
                Operation::Start,
                &[
                    "workflow_id_reserved_in_namespace",
                    "instance_already_started",
                    "task_queue_draining",
                    "compatibility_blocked",
                    "structural_limit_exceeded",
                    "workflow_timeout_storage_range",
                ][..],
            ),
            (
                Operation::DescribeRun,
                &["instance_not_found", "run_not_found", "workflow_history_unreadable", "control_plane_internal_error"],
            ),
            (
                Operation::History,
                &["instance_not_found", "run_not_found", "workflow_history_unreadable", "control_plane_internal_error"],
            ),
            (
                Operation::Cancel,
                &["instance_not_found", "run_not_found", "selected_run_not_current", "run_not_active", "v1_projection_read_only"],
            ),
            (
                Operation::Terminate,
                &["instance_not_found", "run_not_found", "historical_run_command_rejected", "run_not_active", "v1_projection_read_only"],
            ),
            (
                Operation::Archive,
                &["instance_not_found", "historical_run_command_rejected", "run_not_active", "archive_codec_unavailable", "v1_projection_read_only"],
            ),
            (
                Operation::Repair,
                &["instance_not_found", "historical_run_command_rejected", "run_not_active", "request_id_conflict", "v1_projection_read_only"],
            ),
            (
                Operation::Update("u"),
                &[
                    "instance_not_found",
                    "historical_run_command_rejected",
                    "contract_pending",
                    "run_not_active",
                    "unknown_update",
                    "structural_limit_exceeded",
                    "request_id_conflict",
                    "request_id_ambiguous",
                    "update_validator_rejected",
                ],
            ),
            (
                Operation::Query("q"),
                &["instance_not_found", "query_snapshot_exceeds_budget", "query_task_timed_out", "query_outcome_unavailable"],
            ),
            (
                Operation::Signal("s"),
                &["instance_not_found", "structural_limit_exceeded", "runtime_reserved_signal", "request_id_conflict", "request_id_ambiguous"],
            ),
            (
                Operation::SignalWithStart("s"),
                &["instance_already_started", "invalid_signal_name", "structural_limit_exceeded", "request_id_conflict"],
            ),
        ] {
            let listed = reasons(operation);
            for expected in required {
                assert!(
                    listed.iter().any(|reason| reason == expected),
                    "missing {expected} in {listed:?}"
                );
            }
        }
    }
}
