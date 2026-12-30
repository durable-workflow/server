//! First execution slice, deliberately unpublished and opt-in. Signal/query/update
//! arguments use the official codec on a bounded blocking worker.
//! Typed database adapters share transitions; existing PHP data requires qualification.

/// Store methods for every backend: the bounds the shared SQL helpers need,
/// written once rather than in each module.
macro_rules! store_methods {
    ($($body:tt)*) => {
        impl<DB: $crate::runtime::backend::Backend> $crate::runtime::store::Store<DB>
        where
            for<'c> &'c mut DB::Connection: ::sqlx::Executor<'c, Database = DB>,
            DB::Arguments: ::sqlx::IntoArguments<DB>,
            for<'q> &'q str: ::sqlx::Encode<'q, DB> + ::sqlx::Type<DB>,
            for<'q> Option<&'q str>: ::sqlx::Encode<'q, DB>,
            for<'q> Option<DB::EncodedDocument>: ::sqlx::Encode<'q, DB>,
            for<'q> String: ::sqlx::Encode<'q, DB> + ::sqlx::Type<DB>,
            for<'q> i64: ::sqlx::Encode<'q, DB> + ::sqlx::Type<DB>,
            for<'r> i64: ::sqlx::Decode<'r, DB>,
            usize: ::sqlx::ColumnIndex<DB::Row>,
        {
            $($body)*
        }
    };
}

mod abandoned_activities;
mod avro_json_egress;
#[cfg(test)]
pub(crate) use avro_json_egress::test_avro_json_text;
mod avro_json_strict;
mod avro_json_strict_workflow;
mod avro_json_workflow_egress;
#[cfg(test)]
mod avro_json_activity_poll_tests;
mod async_run_summary;
#[cfg(test)]
mod async_run_summary_tests;
mod activity_attempts;
mod activity_cancellation_ack;
mod activity_completion_uploads;
mod activity_deadlines;
mod activity_deliveries;
#[cfg(test)]
mod activity_delivery_tests;
mod activity_failures;
mod activity_heartbeats;
mod activity_lease_renewal;
mod activity_metadata;
mod activity_metadata_read;
mod activity_registrations;
mod activity_results;
mod all_groups;
mod avro_json_ingress;
mod group_cancellation;
mod backend;
mod background_rows;
mod bridge_adapters;
mod bundle_verifier;
mod cancellation;
mod cancellation_cascade;
mod cancellation_turn_repair;
mod capabilities_digest;
#[cfg(test)]
mod capabilities_bench;
mod cancellation_scopes;
mod json_order;
mod scope_checkpoint;
mod refused_commands;
mod scope_cleanup_time;
mod sdk_behavior_flags;
mod child_retries;
mod child_cancellation;
mod child_supervision;
mod children;
mod claim_faults;
mod claims;
mod clock;
mod cluster_info;
mod command_context;
mod command_intent;
mod command_requests;
mod command_values;
pub mod storage_admission;
pub mod poll_capacity;
mod continuations;
mod definition_routing;
#[cfg(test)]
mod describe_snapshot_tests;
#[cfg(test)]
mod codec_regression_tests;
mod control_plane;
mod cooperative;
mod cleanup_lease;
mod timeout_cleanup;
mod cross_kind_poll;
mod carried_polls;
mod continuation;
mod continuation_tail;
mod continuation_v2;
#[cfg(test)]
mod carried_poll_tests;
mod execution;
mod external_config;
mod external_registry;
mod external_storage_binding;
mod external_resolution;
mod follow_up_census;
mod arrivals;
#[cfg(test)]
mod arrivals_tests;
mod external_signals;
mod signal_payloads;
mod signal_with_start;
mod external_transport;
/// Server #1746 (slice 4): the invocable carrier HTTP client.
pub mod invocable_http;
#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod simulation;
mod failure_causes;
mod failure_commands;
mod failure_describe;
mod history_budget;
mod history_pages;
mod history_waits;
mod export_timeline;
mod export_waits;
mod history_export;
mod input_envelope;
mod history_presentation;
mod http;
mod http_request_metrics;
pub mod http_server;
mod lease_credentials;
mod list_pages;
mod local_activities;
mod prepared_local;
mod prepared_local_attempts;
mod memo_limits;
mod observability_context;
mod history_meter;
mod standalone_activities;
mod step_outcomes;
mod argument_contract;
mod archive;
mod auth_guard;
pub mod backup_hold;
mod command_payloads;
mod condition_waits;
mod previous_release;
mod completion_rules;
mod constant_time;
mod deployments;
mod priority_fairness;
mod response_compression;
mod redrive;
mod redrive_plan;
mod replay_clock;
mod memos;
pub mod mysql;
mod nul_characters;
mod namespace_cleanup;
mod namespaces;
mod nexus_operations;
mod operator_dashboard;
mod open_run_summary;
mod open_turns;
mod operator_metrics;
mod payload_cleanup;
mod payload_deletions;
mod payload_discovery;
mod json_body;
mod payload_limits;
mod php_value;
#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod poll_pauses;
mod probe_connections;
#[cfg(test)]
mod test_reply_gate;
mod poll_sweeps;
mod plain_input;
mod poll_liveness;
mod poll_readiness;
pub mod postgres;
mod previews;
mod prometheus_metrics;
mod queries;
mod query_authority;
mod due_timeouts;
mod repair_candidates;
mod repair_pass;
mod repeated_members;
mod report_columns;
mod retention;
mod retention_payloads;
mod retention_plan;
mod runtime_credentials;
mod waterline;
mod waterline_sessions;
mod waterline_ui;
mod run_observation;
mod run_observation_store;
mod run_observation_waits;
pub(crate) mod validation;
pub(crate) mod schedule_cron;
mod schedule_dst;
pub(crate) mod schedule_spec;
pub(crate) mod schedule_zones;
mod schedule_backfill;
#[cfg(test)]
mod schedule_burst_tests;
mod schedule_execution;
mod schedule_dispatch_summary;
mod schedule_http;
mod run_diagnostics;
mod task_queue_build_ids;
mod task_queue_pauses;
mod staged_patch_rollouts;
mod task_queues;
mod query_route;
mod run_describe;
mod v1_projection;
mod workflow_import;
mod workflow_import_shapes;
mod workflow_streams;
mod start_refusals;
pub use start_refusals::{advice, explain};
mod workflow_deadline_limits;
mod schedule_list;
mod schedule_storage;
mod schedules;
mod ready_age;
#[cfg(test)]
mod history_writer_inventory;
#[cfg(test)]
mod ready_age_tests;
#[cfg(test)]
mod poll_sweeps_tests;
#[cfg(test)]
mod maintenance_scan_tests;
#[cfg(test)]
mod service_call_recovery_tests;
#[cfg(test)]
mod sqlite_namespace_plan_tests;
#[cfg(test)]
mod mysql_candidate_tests;
#[cfg(test)]
mod postgres_candidate_tests;
#[cfg(test)]
mod completion_cost_tests;
#[cfg(test)]
mod poll_transaction_tests;
#[cfg(test)]
mod transition_queue_tests;
#[cfg(test)]
mod commit_handoff_tests;
#[cfg(test)]
mod sql_counts;
#[cfg(test)]
mod poll_write_tests;
#[cfg(test)]
mod local_write_tests;
#[cfg(test)]
mod continuation_v2_tests;
#[cfg(test)]
mod run_snapshot_tests;
#[cfg(test)]
mod history_wait_tests;
#[cfg(test)]
mod stack_budget_tests;
mod run_snapshot;
mod replay_census;
mod schema;
pub mod schema_upgrade;
mod search_attribute_upserts;
mod search_attributes;
mod selection_cancellation;
mod selections;
mod service_catalog;
mod service_calls;
mod service_endpoints;
mod sqlite;
mod start_definition;
mod start_request;
mod message_streams;
mod storage_test;
mod storage_faults;
mod store;
mod system_metrics;
mod system_health;
mod task_failures;
mod task_attention;
mod task_repair;
mod task_repair_http;
mod terminal_summary;
mod terminal_updates;
#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod timer_holds;
mod transaction;
mod writer_queue;
mod group_commit;
#[cfg(test)]
mod group_commit_tests;
mod sticky_execution;
mod update_contracts;
mod update_validation;
mod updates;
mod visibility;
mod version_usage;
mod retirement;
mod visibility_query;
mod wait_history;
mod wait_projection;
mod wait_timeouts;
mod worker_contracts;
mod worker_incarnations;
mod worker_poll_fence;
mod worker_refusals;
mod worker_sessions;
mod worker_silence;
mod workflow_poll_requests;
mod worker_management;
mod worker_admission;
mod workflow_failures;
mod workflow_task_guard;
mod workflow_turn_import;
mod workflow_turns;

pub use auth_guard::{AuthGuardSettings, TrustedProxies};
pub use execution::Runtime;
pub use external_config::ExternalPayloadConfig;
pub use invocable_http::Carriers as InvocableCarriers;
pub use memo_limits::StructuralLimits;
pub use http::router;
pub use waterline::{WaterlineEnvironment, WaterlineSettings};
pub use waterline_ui::WaterlineUi;
#[doc(hidden)]
pub use http::route_roles;

/// Debug builds only: whether handlers build the `server_capabilities`
/// object into each worker answer, as before #1916, rather than a slot the
/// digest layer writes. Every answer's bytes are the same either way; a
/// test compares them.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn inline_server_capabilities(inline: bool) {
    capabilities_digest::set_inline(inline);
}

/// Debug builds only: a new `server_capabilities` slot nonce, as a restarted
/// process has, so a test can replay what an earlier process stored.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn restart_capabilities_nonce() {
    capabilities_digest::restart_nonce();
}

/// The worker protocol version native implements and advertises.
pub const WORKER_PROTOCOL_VERSION: &str = "1.20";
pub use query_authority::QueryTaskConfig;

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("{0}")]
    Database(#[from] sqlx::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("native schema migration failed")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("{reason}")]
    Refused {
        status: StatusCode,
        reason: &'static str,
    },
    #[error("protocol operation refused")]
    Protocol { status: StatusCode, response: Value },
    /// Internal handoff from a rolled-back signal attempt to worker validation.
    #[error("protected signal requires argument validation")]
    ProtectedSignalValidation(Box<signal_payloads::ProtectedSignalValidation>),
    /// A transition waited longer than the transition queue deadline for its
    /// turn (Server #1355). Answered like any unavailable storage.
    #[error("transition queue deadline exceeded")]
    TransitionQueueTimeout,
    /// The Server can't hand out this task, for a reason of the task's own
    /// (Server #2210). The poll sets it aside and goes on.
    #[error("{}", .0.cause)]
    TaskFault(Box<claim_faults::Fault>),
}

fn diagnostic_database_code(code: &str) -> Option<&str> {
    (!code.is_empty()
        && code.len() <= 5
        && code
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit()))
    .then_some(code)
}

impl RuntimeError {
    /// Storage that did not answer: a database error, or a transition that
    /// waited past the transition queue deadline (Server #1355). Answered as
    /// `503 storage_unavailable` and retried from durable state, never
    /// recorded as an operation's own failure.
    pub(crate) fn is_storage_unavailable(&self) -> bool {
        matches!(self, Self::Database(_) | Self::TransitionQueueTimeout)
            || matches!(self, Self::TaskFault(fault) if fault.cause.is_storage_unavailable())
    }

    fn storage_diagnostic(&self) -> Option<Value> {
        let kind = match self {
            Self::Database(error) => match error {
                sqlx::Error::Database(_) => "database_query",
                sqlx::Error::PoolTimedOut => "pool_timeout",
                sqlx::Error::PoolClosed => "pool_closed",
                sqlx::Error::RowNotFound => "row_not_found",
                sqlx::Error::ColumnNotFound(_) => "column_not_found",
                sqlx::Error::ColumnDecode { .. } => "column_decode",
                sqlx::Error::Io(_) => "database_io",
                sqlx::Error::Tls(_) => "database_tls",
                sqlx::Error::Protocol(_) => "database_protocol",
                _ => "database_other",
            },
            Self::Io(_) => "io",
            Self::Json(_) => "json",
            Self::Migration(_) => "migration",
            Self::TransitionQueueTimeout => "transition_queue_timeout",
            Self::TaskFault(fault) => return fault.cause.storage_diagnostic(),
            Self::Refused { .. } | Self::Protocol { .. } | Self::ProtectedSignalValidation(_) => return None,
        };
        let (code, number) = match self {
            Self::Database(sqlx::Error::Database(error)) => (
                error
                    .code()
                    .and_then(|code| diagnostic_database_code(&code).map(str::to_owned)),
                error
                    .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                    .map(|error| error.number()),
            ),
            _ => (None, None),
        };
        Some(
            json!({"event":"runtime_storage_unavailable","error_kind":kind,
            "database_code":code,"driver_error_number":number,
            "transient_reason":storage_faults::transient_reason(self)}),
        )
    }

    /// A client- and operator-safe error reason that never exposes raw SQL,
    /// database driver text, filesystem paths, or stored payload fragments.
    /// Storage/IO/JSON/migration failures emit only the bounded
    /// `storage_diagnostic()` JSON to stderr and return `"storage_unavailable"`.
    pub(crate) fn safe_reason(&self) -> String {
        if let Some(diagnostic) = self.storage_diagnostic() {
            eprintln!("{diagnostic}");
            return "storage_unavailable".to_owned();
        }
        match self {
            Self::Refused { reason, .. } => (*reason).to_owned(),
            Self::Protocol { .. } => "protocol operation refused".to_owned(),
            Self::ProtectedSignalValidation(_) => {
                "protected signal requires argument validation".to_owned()
            }
            Self::Database(_)
            | Self::Io(_)
            | Self::Json(_)
            | Self::Migration(_)
            | Self::TransitionQueueTimeout => "storage_unavailable".to_owned(),
            Self::TaskFault(fault) => fault.cause.safe_reason(),
        }
    }

    /// Bounded log line for background maintenance failures: never formats
    /// raw SQL, driver messages, filesystem paths or stored payloads.
    pub(crate) fn background_failure_line(&self, event: &str) -> String {
        if let Some(diagnostic) = self.storage_diagnostic() {
            format!("{event}: {diagnostic}")
        } else {
            format!("{event}: {}", self.safe_reason())
        }
    }

    pub(crate) fn log_background_failure(&self, event: &str) {
        eprintln!("{}", self.background_failure_line(event));
    }
}

impl IntoResponse for RuntimeError {
    fn into_response(self) -> Response {
        if let Some(diagnostic) = self.storage_diagnostic() {
            // Only bounded driver codes and static classifications, never the
            // error's Display/Debug text, payloads, SQL bindings or auth data.
            eprintln!("{diagnostic}");
        }
        let (status, reason) = match self {
            Self::Protocol { status, response } if response["schema"] == external_transport::TYPED_SCHEMA => {
                return external_transport::typed_response(status, response);
            }
            Self::Protocol { status, response } => {
                // `WorkerPollBackpressure` advertises its retry delay.
                let retry = if poll_capacity::is_exhausted(&response) {
                    Some(poll_capacity::RETRY_AFTER_SECONDS)
                } else {
                    // `StorageAdmissionPaused` inside an admitted handler (#951).
                    storage_admission::is_refusal(&response).then_some(storage_admission::RETRY_AFTER_SECONDS as u64)
                };
                let mut answer = (status, Json(response)).into_response();
                if let Some(retry) = retry {
                    answer.headers_mut().insert(
                        axum::http::header::RETRY_AFTER,
                        axum::http::HeaderValue::from(retry),
                    );
                }
                return answer;
            }
            Self::Refused { status, reason } if external_transport::TYPED_REASONS.contains(&reason) => {
                return external_transport::typed_refusal(status, reason);
            }
            Self::Refused { status, reason } => (status, reason),
            Self::ProtectedSignalValidation(_) => (StatusCode::CONFLICT, "protected_signal_validation_unavailable"),
            _ => {
                // Database errors can contain stored payloads. Keep responses
                // and logs bounded; never emit SQL bindings or auth values.
                (StatusCode::SERVICE_UNAVAILABLE, "storage_unavailable")
            }
        };
        (status, Json(json!({"reason": reason, "message": reason}))).into_response()
    }
}

#[cfg(test)]
mod error_diagnostic_tests {
    use super::*;
    use sqlx::Connection;

    /// Server #1355: a transition queue timeout is storage that did not
    /// answer, like a pool timeout: transient, `503 storage_unavailable`, and
    /// passed through by the schedule trigger and backfill instead of being
    /// recorded as their own failure.
    #[test]
    fn a_transition_queue_timeout_is_unavailable_storage() {
        let error = RuntimeError::TransitionQueueTimeout;
        assert!(error.is_storage_unavailable());
        assert!(RuntimeError::Database(sqlx::Error::PoolTimedOut).is_storage_unavailable());
        assert!(!refuse(StatusCode::NOT_FOUND, "schedule_not_found").is_storage_unavailable());
        assert_eq!(storage_faults::transient_reason(&error), Some("backend_unavailable"));
        assert_eq!(error.storage_diagnostic().unwrap()["error_kind"], "transition_queue_timeout");
        assert_eq!(error.into_response().status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn diagnostic_codes_accept_only_bounded_driver_codes() {
        for code in ["HY000", "40001", "23000", "1205", "1555"] {
            assert_eq!(diagnostic_database_code(code), Some(code));
        }
        for code in [
            "",
            "123456",
            "private",
            "SQL payload",
            "123\n",
            "token:value",
        ] {
            assert_eq!(diagnostic_database_code(code), None);
        }
    }

    #[test]
    fn diagnostics_never_render_error_text_or_column_contents() {
        let marker = "SYNTHETIC_PRIVATE_PAYLOAD_AUTH_VALUE";
        for error in [
            RuntimeError::Database(sqlx::Error::Protocol(marker.into())),
            RuntimeError::Database(sqlx::Error::ColumnNotFound(marker.into())),
            RuntimeError::Database(sqlx::Error::ColumnDecode {
                index: marker.into(),
                source: Box::new(std::io::Error::other(marker)),
            }),
            RuntimeError::Io(std::io::Error::other(marker)),
        ] {
            let diagnostic = error.storage_diagnostic().unwrap();
            assert_eq!(diagnostic.as_object().unwrap().len(), 5);
            assert!(!diagnostic.to_string().contains(marker));
            assert_eq!(diagnostic["database_code"], Value::Null);
            assert_eq!(diagnostic["driver_error_number"], Value::Null);
        }
        let timeout = RuntimeError::Database(sqlx::Error::PoolTimedOut)
            .storage_diagnostic()
            .unwrap();
        assert_eq!(timeout["error_kind"], "pool_timeout");
        assert_eq!(timeout["transient_reason"], "backend_unavailable");
    }

    #[test]
    fn ordinary_protocol_refusals_emit_no_storage_diagnostic() {
        assert!(
            refuse(StatusCode::CONFLICT, "original_refusal")
                .storage_diagnostic()
                .is_none()
        );
        assert!(
            RuntimeError::Protocol {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                response: json!({"reason":"original_protocol_refusal"})
            }
            .storage_diagnostic()
            .is_none()
        );
    }

    #[tokio::test]
    async fn real_database_constraint_is_classified_without_query_or_payload() {
        let mut connection = sqlx::SqliteConnection::connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE diagnostic_private_relation (id INTEGER PRIMARY KEY, payload TEXT)",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        let insert = "INSERT INTO diagnostic_private_relation VALUES (1, $1)";
        sqlx::query(insert)
            .bind("SYNTHETIC_PRIVATE_PAYLOAD_AUTH_VALUE")
            .execute(&mut connection)
            .await
            .unwrap();
        let error = sqlx::query(insert)
            .bind("SYNTHETIC_PRIVATE_PAYLOAD_AUTH_VALUE")
            .execute(&mut connection)
            .await
            .unwrap_err();
        let diagnostic = RuntimeError::Database(error).storage_diagnostic().unwrap();
        assert_eq!(diagnostic["error_kind"], "database_query");
        assert!(
            diagnostic["database_code"]
                .as_str()
                .is_some_and(|code| code.parse::<u32>().is_ok())
        );
        assert!(
            !diagnostic
                .to_string()
                .contains("diagnostic_private_relation")
        );
        assert!(
            !diagnostic
                .to_string()
                .contains("SYNTHETIC_PRIVATE_PAYLOAD_AUTH_VALUE")
        );
    }

    #[tokio::test]
    async fn storage_http_status_and_body_remain_redacted() {
        let response = RuntimeError::Database(sqlx::Error::Protocol(
            "SYNTHETIC_PRIVATE_PAYLOAD_AUTH_VALUE".into(),
        ))
        .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"reason":"storage_unavailable","message":"storage_unavailable"})
        );
    }

    #[test]
    fn safe_reason_and_background_logs_redact_storage_and_driver_text() {
        let db = RuntimeError::Database(sqlx::Error::Protocol(
            "SQLSTATE[42S22] SELECT secret_token FROM dw_runtime_credentials".into(),
        ));
        assert_eq!(db.safe_reason(), "storage_unavailable");
        let line = db.background_failure_line("retention_maintenance_failed");
        assert!(line.starts_with("retention_maintenance_failed: "), "{line}");
        assert!(line.contains("\"error_kind\":\"database_protocol\""), "{line}");
        assert!(!line.contains("SQLSTATE"), "{line}");
        assert!(!line.contains("secret_token"), "{line}");

        let io = RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "/etc/private/secret.key",
        ));
        assert_eq!(io.safe_reason(), "storage_unavailable");
        let io_line = io.background_failure_line("run_summary_sweep_failed");
        assert!(!io_line.contains("/etc/private/secret.key"), "{io_line}");

        let json_err = RuntimeError::Json(serde_json::from_str::<Value>("{bad").unwrap_err());
        assert_eq!(json_err.safe_reason(), "storage_unavailable");

        assert_eq!(
            RuntimeError::TransitionQueueTimeout.safe_reason(),
            "storage_unavailable"
        );
        assert_eq!(
            RuntimeError::Refused {
                status: StatusCode::CONFLICT,
                reason: "already_exists",
            }
            .safe_reason(),
            "already_exists"
        );
        assert_eq!(
            RuntimeError::Protocol {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                response: json!({"reason": "validation_failed"}),
            }
            .safe_reason(),
            "protocol operation refused"
        );
    }
}

type Result<T> = std::result::Result<T, RuntimeError>;

fn refuse(status: StatusCode, reason: &'static str) -> RuntimeError {
    RuntimeError::Refused { status, reason }
}

fn text<'a>(body: &'a Value, field: &str) -> Result<&'a str> {
    body.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.len() <= 255)
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"))
}

/// This is transport validation only. Strict datum validation, external
/// references and streamed payload budgets remain required ingress gates.
fn envelope(body: &Value, field: &str) -> Result<String> {
    let value = &body[field];
    if value["codec"] != "avro" || value.as_object().is_none_or(|m| m.len() != 2) {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported_payload_codec",
        ));
    }
    let blob = value["blob"]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 2 * 1024 * 1024
                && !s.starts_with(external_resolution::STORED_PREFIX)
        })
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_payload_envelope"))?;
    Ok(blob.to_owned())
}

/// `normalizeRecordSideEffectCommand`: published SDKs send a side effect's
/// encoded result as a string, with an optional `payload_codec`. An Avro
/// envelope is accepted too, as PHP's payload resolver does.
fn side_effect_result(
    command: &Value,
    external: Option<&external_resolution::PreparedExternal>,
) -> Result<String> {
    let codec = &command["payload_codec"];
    if !codec.is_null() && codec != "avro" {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "unsupported_payload_codec"));
    }
    // A verified reference is stored as the reference, protected or not
    // (Server #1802).
    if let Some(prepared) = external {
        return Ok(prepared.stored());
    }
    match &command["result"] {
        Value::String(blob)
            if !blob.is_empty() && blob.len() <= 2 * 1024 * 1024 && !blob.starts_with(external_resolution::STORED_PREFIX) =>
        {
            Ok(blob.clone())
        }
        Value::String(_) => Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_payload_envelope")),
        _ => envelope(command, "result"),
    }
}

fn wire(blob: &str) -> Value {
    if let Some(envelope) = external_resolution::stored_envelope(blob) {
        return envelope;
    }
    json!({"codec": "avro", "blob": blob})
}

/// Entry points for coverage-guided fuzzing of pure ingress parsers (Server #1959).
#[doc(hidden)]
pub fn fuzz_visibility_query(input: &str) {
    let first = visibility_query::parse(input);
    let second = visibility_query::parse(input);
    assert_eq!(first, second, "non-deterministic visibility_query::parse");
}

#[doc(hidden)]
pub fn fuzz_schedule_cron(input: &str) {
    let _ = schedule_cron::Cron::parse(input);
}
