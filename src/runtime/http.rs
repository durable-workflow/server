use super::laravel_rules::Rule;
use super::json_body::Json;
use axum::{
    Extension, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    body::Body,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};

use super::command_context::CommandRequest;
use super::http_request_metrics::{self, HttpRequestMetrics};
use super::runtime_credentials::Principal;
use super::{Result, Runtime, cancellation::TerminalCommand, refuse, store::{capabilities, capabilities_slot}};

use super::avro_json_ingress::{
    ActivityComplete, ActivityFail, ActivityHeartbeat, ActivityWorkerBody, ContinuationComplete, ControlBody,
    CurrentRun, MessageStreamAppend, QueryComplete, ScopeCheckpoint, SelectedRun, SelectedRunUpdate, SignalWithStart, Update,
    WorkflowTaskComplete, WorkflowWorkerBody,
};

#[derive(Clone)]
pub(super) struct AuthenticatedPrincipal {
    pub(super) principal: super::runtime_credentials::Principal,
}

pub fn router(runtime: Runtime) -> Router {
    let request_metrics = HttpRequestMetrics::new(matches!(
        std::env::var("DW_HTTP_ACCESS_LOG").as_deref(), Ok("1" | "true"),
    ));
    let app = Router::new()
        .route("/api/health", get(health))
        .route("/api/ready", get(ready))
        .route("/api/cluster/info", get(cluster))
        .route(
            "/api/namespaces",
            get(list_namespaces).post(create_namespace),
        )
        .route(
            "/api/namespaces/{namespace}",
            get(describe_namespace).put(update_namespace).delete(delete_namespace),
        )
        // Server #522: a read-only preview of a proposed retention policy.
        .route("/api/namespaces/{namespace}/retention-plan", post(retention_plan))
        .route("/api/namespaces/{namespace}/retention-plan/apply", post(apply_retention_plan))
        .route(
            "/api/namespaces/{namespace}/external-storage",
            axum::routing::put(super::external_transport::set_policy),
        )
        .route(
            "/api/external-payloads/v1",
            post(super::external_transport::upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/external-payloads/v1/{reference_id}",
            get(super::external_transport::fetch),
        )
        .route("/api/storage/test", post(storage_test))
        .route(
            "/api/search-attributes",
            get(list_search_attributes).post(create_search_attribute),
        )
        .route("/api/runtime-credentials", get(list_runtime_credentials))
        .route(
            "/api/runtime-credentials/{credential_id}",
            get(show_runtime_credential)
                .put(upsert_runtime_credential)
                .delete(revoke_runtime_credential),
        )
        .route(
            "/api/runtime-credentials/{credential_id}/rotate",
            post(rotate_runtime_credential),
        )
        .route(
            "/api/search-attributes/{name}",
            delete(delete_search_attribute),
        )
        .route("/api/workflows", get(list_workflows).post(start))
        .route("/api/workflow-version-usage", get(version_usage))
        .route("/api/bridge-adapters/webhook/{adapter}", post(bridge_webhook))
        .route("/api/workflows/import/embedded-v2", post(import_embedded_v2))
        .route("/api/workflows/import/waterline-v1", post(import_waterline_v1))
        .route("/api/activities", get(list_activities).post(start_activity))
        .route("/api/activities/{activity_id}", get(show_activity))
        .route(
            "/api/schedules",
            get(super::schedule_list::list).post(super::schedule_http::create),
        )
        .route(
            "/api/schedules/{schedule_id}",
            get(super::schedule_http::describe)
                .put(super::schedule_http::update)
                .delete(super::schedule_http::remove),
        )
        .route(
            "/api/schedules/{schedule_id}/history",
            get(super::schedule_http::history),
        )
        .route(
            "/api/schedules/{schedule_id}/pause",
            post(super::schedule_http::pause),
        )
        .route(
            "/api/schedules/{schedule_id}/resume",
            post(super::schedule_http::resume),
        )
        .route(
            "/api/schedules/{schedule_id}/trigger",
            post(super::schedule_http::trigger),
        )
        .route(
            "/api/schedules/{schedule_id}/backfill",
            post(super::schedule_http::backfill),
        )
        .route("/api/workflows/{workflow_id}", get(describe_current))
        .route(
            "/api/workflows/{workflow_id}/observation",
            get(super::run_observation::current),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/observation",
            get(super::run_observation::selected),
        )
        .route("/api/workflows/{workflow_id}/runs", get(list_runs))
        .route("/api/workflows/{workflow_id}/nexus-operations", get(nexus_operations_current))
        .route("/api/workflows/{workflow_id}/runs/{run_id}/nexus-operations", get(nexus_operations_run))
        .route("/api/workflows/{workflow_id}/cancel", post(cancel_current))
        .route(
            "/api/workflows/{workflow_id}/terminate",
            post(terminate_current),
        )
        .route("/api/workflows/{workflow_id}/repair", post(repair_current))
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/repair",
            post(repair_run),
        )
        .route("/api/workflows/{workflow_id}/debug", get(debug_current))
        .route("/api/workflows/{workflow_id}/message-streams", get(list_message_streams))
        .route("/api/workflows/{workflow_id}/message-streams/{stream_name}", get(show_message_stream))
        .route(
            "/api/workflows/{workflow_id}/message-streams/{stream_name}/messages",
            post(append_message),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/debug",
            get(debug_run),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/streams",
            get(super::workflow_streams::list),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/streams/{stream_name}",
            get(super::workflow_streams::show),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/streams/{stream_name}/items",
            get(super::workflow_streams::items).post(super::workflow_streams::append),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/streams/{stream_name}/close",
            post(super::workflow_streams::close),
        )
        .route(
            "/api/workflows/{workflow_id}/request-cancellation",
            post(request_cancellation_current),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/request-cancellation",
            post(request_cancellation_run),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/cancel",
            post(cancel_run),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/terminate",
            post(terminate_run),
        )
        .route("/api/workflows/{workflow_id}/archive", post(archive_current))
        .route("/api/workflows/{workflow_id}/runs/{run_id}/archive", post(archive_run))
        .route("/api/workflows/{workflow_id}/runs/{run_id}/redrive", post(redrive_run))
        .route(
            "/api/workflows/{workflow_id}/query/{query_name}",
            post(query_current),
        )
        .route(
            "/api/workflows/{workflow_id}/update/{update_name}",
            post(update_current),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/update/{update_name}",
            post(update_run),
        )
        .route(
            "/api/workflows/{workflow_id}/updates/{update_id}",
            get(read_update),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/updates/{update_id}",
            get(read_run_update),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/query/{query_name}",
            post(query_run),
        )
        .route(
            "/api/workflows/{workflow_id}/signal/{signal_name}",
            post(signal_current),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/signal/{signal_name}",
            post(signal_run),
        )
        .route(
            "/api/workflows/{workflow_id}/signal-with-start/{signal_name}",
            post(signal_with_start),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}",
            get(describe_run),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/history",
            get(history),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/history/export",
            get(history_export),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/activities",
            get(activities),
        )
        .route(
            "/api/workflows/{workflow_id}/runs/{run_id}/activities/{activity_id}/result",
            get(activity_result),
        )
        .route("/api/worker/register", post(register))
        .route("/api/worker/heartbeat", post(worker_heartbeat))
        .route("/api/worker/sessions", post(create_worker_session))
        .route("/api/worker/sessions/{session_id}", delete(close_worker_session))
        .route("/api/worker/sessions/{session_id}/heartbeat", post(heartbeat_worker_session))
        .route("/api/worker-sessions", get(list_worker_sessions))
        .route("/api/worker-sessions/{session_id}", get(show_worker_session))
        .route("/api/worker/registrations/{worker_id}", delete(deregister))
        .route(
            "/api/worker/registrations/{worker_id}/deregister",
            post(deregister_fenced),
        )
        .route("/api/system/operator-metrics", get(operator_metrics))
        .route("/api/system/health", get(system_health))
        .route("/api/system/metrics", get(system_metrics).post(system_metrics))
        .route("/api/system/prometheus-metrics", get(prometheus_metrics))
        // Server #534: the Prometheus text exposition autoscalers scrape.
        .route("/metrics", get(prometheus_exposition))
        .route("/api/system/external-payload-cleanup", get(payload_cleanup_status))
        .route("/api/system/external-payload-cleanup/pass", post(payload_cleanup_pass))
        .route("/api/system/external-payload-backup-hold", get(backup_hold_status))
        .route("/api/system/external-payload-backup-hold/acquire", post(acquire_backup_hold))
        .route("/api/system/external-payload-backup-hold/renew", post(renew_backup_hold))
        .route("/api/system/external-payload-backup-hold/release", post(release_backup_hold))
        .route("/api/system/operator-dashboard", get(operator_dashboard))
        .route("/api/system/operator-dashboard/bounded", get(bounded_operator_dashboard))
        .route(
            "/api/system/operator-dashboard/bounded/workflow-types",
            get(workflow_type_operator_dashboard),
        )
        .route("/api/system/repair", get(repair_status))
        .route("/api/system/repair/pass", post(repair_pass))
        .route("/api/system/retention", get(retention_status))
        .route("/api/system/retention/pass", post(retention_pass))
        .route("/api/system/activity-timeouts", get(activity_timeout_status))
        .route("/api/system/activity-timeouts/pass", post(activity_timeout_pass))
        .route("/api/workers", get(list_workers))
        .route("/api/task-queues", get(list_task_queues))
        .route("/api/service-endpoints", get(service_endpoints_index).post(service_endpoint_store))
        .route(
            "/api/service-endpoints/{endpoint}",
            get(service_endpoint_show).put(service_endpoint_update).delete(service_endpoint_destroy),
        )
        .route("/api/service-endpoints/{endpoint}/services", get(services_index).post(service_store))
        .route(
            "/api/service-endpoints/{endpoint}/services/{service}",
            get(service_show).put(service_update).delete(service_destroy),
        )
        .route(
            "/api/service-endpoints/{endpoint}/services/{service}/operations",
            get(operations_index).post(operation_store),
        )
        .route(
            "/api/service-endpoints/{endpoint}/services/{service}/operations/{operation}",
            get(operation_show).put(operation_update).delete(operation_destroy),
        )
        .route(
            "/api/service-endpoints/{endpoint}/services/{service}/operations/{operation}/execute",
            post(operation_execute),
        )
        .route(
            "/api/service-endpoints/{endpoint}/services/{service}/operations/{operation}/service-calls/{call}",
            get(service_call_show),
        )
        .route(
            "/api/service-endpoints/{endpoint}/services/{service}/operations/{operation}/service-calls/{call}/cancel",
            post(service_call_cancel),
        )
        .route("/api/service-catalog/{catalog}", get(service_catalog_list))
        .route("/api/service-catalog/{catalog}/{id}", get(service_catalog_show))
        .route("/api/task-queues/{task_queue}", get(describe_task_queue))
        .route("/api/task-queues/{task_queue}/build-ids", get(task_queue_build_ids))
        .route("/api/task-queues/{task_queue}/priority-fairness", get(priority_fairness))
        .route("/api/task-queues/{task_queue}/build-ids/promote", post(build_id_promote))
        .route("/api/task-queues/{task_queue}/build-ids/drain", post(build_id_drain))
        .route("/api/task-queues/{task_queue}/build-ids/resume", post(build_id_resume))
        .route("/api/task-queues/{task_queue}/retirement", get(task_queue_retirement))
        .route("/api/task-queues/{task_queue}/retire", post(task_queue_retire))
        .route("/api/task-queues/{task_queue}/activity-dispatch", get(activity_dispatch))
        .route("/api/task-queues/{task_queue}/activity-dispatch/pause", post(pause_activity_dispatch))
        .route("/api/task-queues/{task_queue}/activity-dispatch/resume", post(resume_activity_dispatch))
        .route("/api/deployments", get(list_deployments))
        .route("/api/deployments/{*name}", get(show_deployment).post(deployment_action))
        .route(
            "/api/workers/{worker_id}",
            get(describe_worker).delete(remove_worker),
        )
        .route("/api/worker/workflow-tasks/poll", post(poll_workflow))
        .route("/api/worker/workflow-tasks/offers", post(offer_workflow))
        .route(
            "/api/worker/workflow-tasks/{task_id}/deliver-cancellation",
            post(deliver_cancellation),
        )
        .route(
            "/api/worker/workflow-tasks/{task_id}/heartbeat",
            post(heartbeat_task),
        )
        .route(
            "/api/worker/workflow-tasks/{task_id}/cancellation-scopes/open",
            post(open_cancellation_scope),
        )
        .route(
            "/api/worker/workflow-tasks/{task_id}/cancellation-scopes/prepare",
            post(prepare_cancellation_scope),
        )
        .route(
            "/api/worker/workflow-tasks/{task_id}/cancellation-scopes/deliver",
            post(deliver_cancellation_scope),
        )
        .route(
            "/api/worker/workflow-tasks/{task_id}/cancellation-scopes/checkpoint",
            post(checkpoint_cancellation_scope),
        )
        // Native lacks the prepared local-activity role: refused as PHP
        // refuses them without it (prepared_local.rs).
        .route("/api/worker/workflow-tasks/{task_id}/local-activities/prepare", post(prepare_local_activity))
        .route("/api/worker/workflow-tasks/{task_id}/local-activities/recover", post(recover_local_activity))
        .route("/api/worker/workflow-tasks/{task_id}/local-activities/checkpoint", post(checkpoint_local_activities))
        .route("/api/worker/workflow-tasks/{task_id}/local-activities/checkpoint-group", post(checkpoint_local_group))
        .route("/api/worker/workflow-tasks/{task_id}/local-activities/{attempt_id}/control", post(control_local_activity))
        .route("/api/worker/workflow-tasks/{task_id}/local-activities/{attempt_id}/heartbeat", post(heartbeat_local_activity))
        .route("/api/worker/workflow-tasks/{task_id}/local-activities/{attempt_id}/outcome", post(outcome_local_activity))
        .route(
            "/api/worker/workflow-tasks/{task_id}/local-activities/{attempt_id}/acknowledge-cancellation",
            post(acknowledge_local_activity_cancellation),
        )
        .route(
            "/api/worker/workflow-tasks/{task_id}/complete",
            post(complete_workflow),
        )
        .route(
            "/api/worker/workflow-tasks/{task_id}/fail",
            post(fail_workflow_task),
        )
        .route("/api/worker/activity-tasks/poll", post(poll_activity))
        .route("/api/worker/activity-tasks/{task_id}/admit", post(admit_activity_delivery))
        .route("/api/worker/activity-tasks/{task_id}/release", post(release_activity_delivery))
        .route("/api/worker/activity-tasks/offers", post(offer_activity))
        .route(
            "/api/worker/activity-tasks/{task_id}/status",
            post(activity_status),
        )
        .route(
            "/api/worker/activity-tasks/{task_id}/heartbeat",
            post(heartbeat_activity),
        )
        .route(
            "/api/worker/activity-tasks/{task_id}/renew-lease",
            post(renew_activity_lease),
        )
        .route(
            "/api/worker/activity-tasks/{task_id}/acknowledge-cancellation",
            post(acknowledge_activity_cancellation),
        )
        .route(
            "/api/worker/activity-tasks/{task_id}/fail",
            post(fail_activity),
        )
        .route(
            "/api/worker/workflow-tasks/{task_id}/history",
            post(task_history),
        )
        .route(
            "/api/worker/activity-tasks/{task_id}/complete",
            post(complete_activity),
        )
        .route(
            "/api/worker/activity-tasks/{task_id}/continuation/history",
            post(continuation_history),
        )
        .route(
            "/api/worker/activity-tasks/{task_id}/continuation/complete",
            post(complete_activity_continuation),
        )
        .route("/api/worker/query-tasks/poll", post(poll_query))
        .route("/api/worker/query-tasks/offers", post(offer_query))
        .route(
            "/api/worker/query-tasks/{task_id}/status",
            get(query_status),
        )
        .route(
            "/api/worker/query-tasks/{task_id}/complete",
            post(complete_query),
        )
        .route("/api/worker/query-tasks/{task_id}/fail", post(fail_query))
        .route("/api/worker/update-validation-tasks/poll", post(poll_update_validation))
        .route("/api/worker/update-validation-tasks/offers", post(offer_validation))
        .route(
            "/api/worker/update-validation-tasks/{task_id}/approve",
            post(approve_update_validation),
        )
        .route(
            "/api/worker/update-validation-tasks/{task_id}/reject",
            post(reject_update_validation),
        );
    let app = if runtime.workflow_turn_negotiation() {
        app.route("/api/task-queues/{task_queue}/staged-workflow-patches", get(list_staged_workflow_patches).post(stage_workflow_patch))
            .route("/api/task-queues/{task_queue}/staged-workflow-patches/activate", post(activate_workflow_patch))
            .route("/api/workflows/import/history", post(import_history_v3))
    } else {
        app
    };
    let api = app
        .fallback(route_fallback)
        .method_not_allowed_fallback(route_fallback)
        .layer(middleware::from_fn(super::waterline_import::read_only_guard))
        .layer(middleware::from_fn(empty_list_body))
        // `payload_limits` reads and bounds every body first.
        .layer(DefaultBodyLimit::disable())
        // Storage admission runs after authentication, role, protocol and
        // namespace checks (Server #951).
        .layer(middleware::from_fn_with_state(runtime.clone(), storage_admission_guard))
        .layer(middleware::from_fn_with_state(runtime.clone(), guard))
        .layer(middleware::from_fn(super::payload_limits::enforce))
        // After the worker envelope is complete (server#1001), and inside
        // compression: the digest layer reads the plain JSON body, and
        // compression must encode what it returns.
        .layer(middleware::from_fn(super::capabilities_digest::elide))
        // PHP's CompressResponse wraps every answer, refusals included.
        .layer(middleware::from_fn(super::response_compression::compress))
        .layer(middleware::from_fn(http_request_metrics::observe))
        .layer(Extension(request_metrics))
        .with_state(runtime.clone());
    // DW_WATERLINE_ENABLED (server#1691): sessions and the cookie mount in
    // front of the API, which is otherwise unchanged.
    super::waterline::mount(api, runtime)
}

/// Laravel reads a JSON `[]` body as the same empty input as `{}`. Clients
/// such as the CLI send `[]` for a command without fields.
async fn empty_list_body(request: Request, next: Next) -> Response {
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok())
        .and_then(|length| length.parse::<u64>().ok());
    let known = declared.or_else(|| axum::body::HttpBody::size_hint(request.body()).exact());
    let short = known.is_some_and(|length| length <= 16);
    if !short {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 16).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // PHP reads an empty body, like `[]`, as empty input.
    let empty = bytes.trim_ascii().is_empty()
        && matches!(parts.method, axum::http::Method::POST | axum::http::Method::PUT | axum::http::Method::PATCH);
    let body = if bytes.trim_ascii() == b"[]" || empty {
        parts.headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("2"));
        if empty && !parts.headers.contains_key(header::CONTENT_TYPE) {
            parts.headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        Body::from("{}")
    } else {
        Body::from(bytes)
    };
    next.run(Request::from_parts(parts, body)).await
}

/// How a principal authenticated. A Waterline session (server#1691)
/// re-checks its credential by this on every request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Credential {
    /// A configured role token: worker, operator, admin or viewer.
    Role(&'static str),
    /// `DW_METRICS_TOKEN`.
    Metrics,
    /// `DW_AUTH_TOKEN`.
    Legacy,
    /// A database runtime credential.
    Runtime,
    /// `DW_AUTH_DRIVER=none`.
    Anonymous,
}

/// Static (in-memory) credential check: anonymous driver, role tokens, viewer,
/// metrics, and legacy token. Never touches the database.
fn authenticate_static(runtime: &Runtime, provided: Option<&str>) -> Option<(Principal, Credential)> {
    // The none driver admits every request as the anonymous administrator.
    if runtime.auth.anonymous {
        let mut principal = Principal::role("admin", "none", true);
        principal.subject = "anonymous".into();
        return Some((principal, Credential::Anonymous));
    }
    let provided = provided.filter(|token| !token.is_empty())?;
    // Match configured roles before the legacy credential, matching PHP's
    // collision precedence. Equal-length secret contents use constant-time
    // comparison; empty secrets never authenticate; secrets never enter
    // response or diagnostic values.
    let matches = |secret: Option<&str>| {
        secret
            .filter(|secret| !secret.is_empty())
            .is_some_and(|secret| super::constant_time::eq_str(provided, secret))
    };
    for (secret, role) in runtime.role_tokens.iter().zip(["worker", "operator", "admin"]) {
        if matches(secret.as_deref()) {
            return Some((Principal::role(role, "token", false), Credential::Role(role)));
        }
    }
    // The read-only credential (server#1691). Startup refuses a value
    // shared with any other token, so the order cannot widen it.
    if matches(runtime.viewer_token.as_deref()) {
        return Some((Principal::role("viewer", "token", false), Credential::Role("viewer")));
    }
    // The scrape-only credential (Server #534). Startup refuses a value
    // shared with any other token, so the order cannot widen it.
    if matches(runtime.metrics_token.as_deref()) {
        return Some((Principal::role("metrics", "token", false), Credential::Metrics));
    }
    if matches(Some(&*runtime.token)) {
        let mut principal = Principal::role("admin", "token", runtime.role_tokens.iter().all(Option::is_none));
        principal.subject = "legacy-token".into();
        principal.claims = json!({"legacy_credential": true});
        return Some((principal, Credential::Legacy));
    }
    None
}

/// `ConfiguredAuthProvider::authenticate` for a bearer token: the principal
/// it authenticates, or `None`. An error is a runtime credential lookup that
/// failed; the caller decides how to answer it.
pub(super) async fn authenticate(runtime: &Runtime, provided: Option<&str>) -> Result<Option<(Principal, Credential)>> {
    if let Some(authenticated) = authenticate_static(runtime, provided) {
        return Ok(Some(authenticated));
    }
    // Database runtime credentials follow the configured tokens.
    if runtime.auth.runtime_credentials
        && let Some(provided) = provided.filter(|token| !token.is_empty())
    {
        return Ok(runtime.runtime_credential_principal(provided).await?.map(|principal| (principal, Credential::Runtime)));
    }
    Ok(None)
}

async fn guard(State(runtime): State<Runtime>, mut request: Request, next: Next) -> Response {
    request.extensions_mut().insert(runtime.clone());
    let path = request.uri().path().to_owned();
    if path == "/api/health" || path == "/api/ready" {
        return next.run(request).await;
    }
    let worker = path == "/api/worker" || path.starts_with("/api/worker/");
    let payload =
        path == "/api/external-payloads/v1" || path.starts_with("/api/external-payloads/v1/");
    let peer_ip = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(address)| address.ip());
    let client_ip = runtime.auth_guard.client_ip(peer_ip, request.headers());
    let route_group = super::auth_guard::route_group(&path, false);
    // A Waterline session (server#1691) authenticated this request already;
    // only the Waterline front inserts its principal.
    let session = request.extensions_mut().remove::<super::waterline::SessionPrincipal>();
    let provided = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);
    let authenticated = match session {
        Some(super::waterline::SessionPrincipal(principal)) => Some((principal, false)),
        None => {
            if let Some((principal, credential)) = authenticate_static(&runtime, provided.as_deref()) {
                Some((principal, credential == Credential::Legacy))
            } else if let Some(retry_after) = runtime.auth_guard.retry_after(client_ip.as_deref()) {
                // Static tokens already matched above without DB cost. Once a
                // client IP exceeds the failed-auth budget, short-circuit before
                // querying runtime credentials so bad tokens cannot load the DB.
                runtime.auth_guard.record_failure(
                    route_group,
                    "auth_rate_limited",
                    StatusCode::TOO_MANY_REQUESTS,
                    client_ip.as_deref(),
                );
                let mut response = admission_error(
                    request,
                    worker,
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({
                        "reason": "auth_rate_limited",
                        "message": "Too many failed authentication attempts. Wait, then retry.",
                        "retry_after_seconds": retry_after,
                    }),
                )
                .await;
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(retry_after));
                return response;
            } else if runtime.auth.runtime_credentials
                && let Some(token) = provided.as_deref().filter(|token| !token.is_empty())
            {
                match runtime.runtime_credential_principal(token).await {
                    Ok(principal) => principal.map(|principal| (principal, false)),
                    // A database that cannot be reached for now, as during a failover,
                    // is retryable: the same 503 shape and Retry-After as other
                    // transient storage refusals. Only bounded driver codes reach the
                    // log, never the token or the error text. Transient storage
                    // failures never count against the failed-auth rate limit.
                    Err(error) if super::worker_incarnations::transient_reason(&error).is_some() => {
                        if let Some(diagnostic) = error.storage_diagnostic() {
                            eprintln!("{diagnostic}");
                        }
                        let reason = super::worker_incarnations::transient_reason(&error).expect("checked transient");
                        let mut response = admission_error(request, worker, StatusCode::SERVICE_UNAVAILABLE,
                            json!({"reason":reason,"retryable":true,"retry_after_seconds":CREDENTIAL_RETRY_AFTER_SECONDS,
                                "message":"Database runtime credential authentication is temporarily unavailable. Retry the request."})).await;
                        response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(CREDENTIAL_RETRY_AFTER_SECONDS));
                        return response;
                    }
                    Err(_) => {
                        return admission_error(request, worker, StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"reason":"server_error",
                                "message":"Database runtime credential authentication is enabled but unavailable."})).await;
                    }
                }
            } else {
                None
            }
        }
    };
    let Some((principal, _legacy_credential)) = authenticated else {
        runtime.auth_guard.record_auth_failure_attempt(client_ip.as_deref());
        let failure_reason = if payload { "external_payload_unauthorized" } else { "unauthorized" };
        runtime.auth_guard.record_failure(
            route_group,
            failure_reason,
            StatusCode::UNAUTHORIZED,
            client_ip.as_deref(),
        );
        if payload {
            return admission_error(
                request,
                false,
                StatusCode::UNAUTHORIZED,
                super::external_transport::error_body(
                    StatusCode::UNAUTHORIZED,
                    "external_payload_unauthorized",
                ),
            )
            .await;
        }
        return admission_error(
            request,
            worker,
            StatusCode::UNAUTHORIZED,
            json!({"reason":"unauthorized", "message":"Invalid or missing authentication token."}),
        )
        .await;
    };
    let allowed_roles = principal_route_roles(
        &principal,
        request.method(),
        &path,
        request.headers().contains_key("x-durable-workflow-payload-completion"),
    );
    // `RouteAuthorizationResource`: the requested namespace, and the target
    // of a namespace route.
    let requested_namespace = match request.headers().get("x-namespace") {
        Some(header) => header.to_str().unwrap_or("").to_lowercase(),
        None => Query::<std::collections::HashMap<String, String>>::try_from_uri(request.uri())
            .ok()
            .and_then(|Query(fields)| fields.get("namespace").cloned())
            .unwrap_or_else(|| "default".into())
            .to_lowercase(),
    };
    let namespace_family = path == "/api/namespaces" || path.starts_with("/api/namespaces/");
    // A namespace route names its target in the path, or else in `name`.
    // PHP also reads `name` from a JSON body; only creating a namespace sends
    // one, and that needs an admin, which native never binds to a tenant.
    let target_namespace = match path.strip_prefix("/api/namespaces/").and_then(|rest| rest.split('/').next()) {
        Some(segment) if !segment.is_empty() => Some(segment.trim().to_lowercase()),
        _ if namespace_family => Query::<std::collections::HashMap<String, String>>::try_from_uri(request.uri())
            .ok()
            .and_then(|Query(fields)| fields.get("name").map(|name| name.trim().to_lowercase()))
            .filter(|name| !name.is_empty()),
        _ => None,
    };
    if !principal.allows(allowed_roles, &requested_namespace, target_namespace.as_deref(), namespace_family) {
        runtime.auth_guard.record_failure(
            route_group,
            "forbidden",
            StatusCode::FORBIDDEN,
            client_ip.as_deref(),
        );
        // PHP's `RequireRole` answers the payload transport in its typed
        // error, as the transport spec and discovery publish (401 and 403).
        if payload {
            let mut body = super::external_transport::error_body(StatusCode::FORBIDDEN, "external_payload_unauthorized");
            body["message"] = json!("Authenticated role is not allowed to access this endpoint.");
            return admission_error(request, false, StatusCode::FORBIDDEN, body).await;
        }
        return admission_error(request, worker, StatusCode::FORBIDDEN, json!({
            "reason":"forbidden", "message":"Authenticated role is not allowed to access this endpoint.",
            "role":principal.primary_role(), "allowed_roles":allowed_roles,
        })).await;
    }
    let header = if worker {
        "x-durable-workflow-protocol-version"
    } else {
        "x-durable-workflow-control-plane-version"
    };
    let version = if worker { super::WORKER_PROTOCOL_VERSION } else { "2" };
    let requested = request
        .headers()
        .get(header)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    // The negotiated continuation contract is scoped to its task reports.
    let task_operation = path.strip_prefix("/api/worker/workflow-tasks/")
        .and_then(|path| path.split_once('/'))
        .filter(|(task, _)| !task.is_empty()).map(|(_, operation)| operation);
    let continuation_request = request.method() == Method::POST && matches!(task_operation, Some("complete" | "fail"));
    let activity_completion = path.strip_prefix("/api/worker/activity-tasks/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(task, operation)| !task.is_empty() && operation == "complete");
    let flag_reader_route = runtime.workflow_turn_mode().reads_sdk_behavior_flags()
        && match (request.method().as_str(), path.split('/').collect::<Vec<_>>().as_slice()) {
            ("POST", ["", "api", "worker", "query-tasks" | "update-validation-tasks", "poll"]) => true,
            ("POST", ["", "api", "worker", "query-tasks", _, "complete" | "fail"]) => true,
            ("POST", ["", "api", "worker", "update-validation-tasks", _, "approve" | "reject"]) => true,
            ("GET", ["", "api", "worker", "query-tasks", _, "status"]) => true,
            _ => false,
        };
    let turn_request = flag_reader_route || request.method() == Method::POST && runtime.workflow_turn_negotiation()
        && (continuation_request || activity_completion
            // A heartbeat carries no turns, but Go workers send 1.24 on it
            // since v1.10.0 (Server #2096).
            || matches!(task_operation, Some("history" | "heartbeat" | "cancellation-scopes/checkpoint"))
            || path == "/api/worker/workflow-tasks/poll");
    let maximum_worker_minor = if continuation_request {
        super::continuations::TARGET_BUILD_PROTOCOL_MINOR
    } else {
        super::DEFAULT_WORKER_PROTOCOL_MAXIMUM_MINOR
    };
    let compatible = if worker {
        requested.is_some_and(|v| {
            v.split_once('.').is_some_and(|(major, minor)| {
                major == "1"
                    && !minor.is_empty()
                    && minor.bytes().all(|c| c.is_ascii_digit())
                    && minor.parse::<u8>().is_ok_and(|n| n <= maximum_worker_minor
                        || (turn_request && n == super::workflow_turns::PROTOCOL_MINOR && v == super::workflow_turns::PROTOCOL_VERSION))
            })
        })
    } else {
        // A scraper cannot be relied on to send the control-plane header.
        requested == Some(version) || (path == "/api/cluster/info" || path == METRICS_PATH) && requested.is_none()
    };
    if !compatible && !payload {
        let missing = requested.is_none();
        let reason = match (worker, missing) {
            (true, true) => "missing_protocol_version",
            (true, false) => "unsupported_protocol_version",
            (false, true) => "missing_control_plane_version",
            (false, false) => "unsupported_control_plane_version",
        };
        let diagnostic = match (worker, missing) {
            (true, true) => "Missing worker protocol version header.",
            (true, false) => "Unsupported worker protocol version.",
            (false, true) => "Missing control-plane version header.",
            (false, false) => "Unsupported control-plane version.",
        };
        let remediation = if missing {
            if worker {
                "Send the X-Durable-Workflow-Protocol-Version: 1.20 header on worker protocol requests.".to_owned()
            } else {
                "Send the X-Durable-Workflow-Control-Plane-Version: 2 header on control-plane requests.".to_owned()
            }
        } else if worker {
            format!(
                "Worker requested protocol version {}; this server supports 1.20. Workers may target any 1.x version with x ≤ 20. Upgrade the worker to a release that targets a compatible version, or connect to a server that matches.",
                requested.unwrap()
            )
        } else {
            format!(
                "Client requested control-plane version {}; this server only supports 2. Upgrade the client to a release that targets control-plane 2, or connect to a server that supports {}.",
                requested.unwrap(),
                requested.unwrap()
            )
        };
        let mut body = json!({"reason":reason, "supported_version":version, "requested_version":requested, "remediation":remediation});
        body[if worker { "error" } else { "message" }] = json!(diagnostic);
        return admission_error(request, worker, StatusCode::BAD_REQUEST, body).await;
    }
    // Namespace resolution must precede every runtime mutation. A header wins
    // over the query selector; neither may silently select the default peer.
    if path != "/api/cluster/info"
        && path != "/api/namespaces"
        && !path.starts_with("/api/namespaces/")
    {
        let namespace = if let Some(header) = request.headers().get("x-namespace") {
            header.to_str().unwrap_or("").to_ascii_lowercase()
        } else {
            let fields =
                Query::<std::collections::HashMap<String, String>>::try_from_uri(request.uri());
            match fields {
                Ok(Query(fields)) if !fields.keys().any(|key| key.starts_with("namespace[")) =>
                    fields.get("namespace").map(String::as_str).unwrap_or("default").to_ascii_lowercase(),
                // Non-scalar or malformed selectors are outside this bounded
                // contract; refuse them without reaching default-namespace state.
                _ => return admission_error(request, worker, StatusCode::BAD_REQUEST,
                    json!({"reason":"invalid_namespace", "message":"Namespace must be a scalar string."})).await,
            }
        };
        let exists = match runtime.namespace_exists(&namespace).await {
            Ok(exists) => exists,
            // A storage failure here is still an answer on this plane: it gets
            // the same envelope and version header as a handler's answer.
            Err(error) => return finish_answer(error.into_response(), worker, header, version).await,
        };
        if !exists {
            let body = json!({"reason":"namespace_not_found", "namespace":namespace,
                "message":format!("Namespace '{namespace}' does not exist."),
                "remediation":"Register the namespace via POST /api/namespaces, or send an X-Namespace header naming an existing namespace."});
            return admission_error(request, worker, StatusCode::NOT_FOUND, body).await;
        }
        if namespace != "default" && !named_namespace_operation(request.method().as_str(), &path) {
            // A request PHP has no route for gets PHP's 404 or 405 in any
            // namespace; only an operation PHP serves is refused here.
            if !matches!(super::route_fallback::answer(request.method().as_str(), &path),
                super::route_fallback::Answer::NotImplemented)
            {
                return route_fallback(request.method().clone(), request.uri().clone()).await;
            }
            return admission_error(request,worker,StatusCode::UNPROCESSABLE_ENTITY,
                json!({"reason":"development_namespace_operation_unqualified","namespace":namespace,
                    "message":"This operation is not implemented for named namespaces in the unpublished execution slice."})).await;
        }
        request
            .extensions_mut()
            .insert(runtime.in_namespace(&namespace));
    }
    request.extensions_mut().insert(AuthenticatedPrincipal {
        principal,
    });
    // The workflow route a typed refusal came from, to name the workflow
    // in its envelope.
    let route = (!worker && path.starts_with("/api/workflows")).then(|| {
        let mut route = Request::new(Body::empty());
        *route.method_mut() = request.method().clone();
        *route.uri_mut() = request.uri().clone();
        *route.extensions_mut() = request.extensions().clone();
        route
    });
    let mut response = next.run(request).await;
    if response.extensions().get::<super::external_transport::TypedRefusal>().is_some() && (worker || route.is_some()) {
        response = typed_refusal_envelope(response, route, worker).await;
    }
    let mut response = finish_answer(response, worker, header, version).await;
    let advertise = runtime.advertised_projections();
    if worker && response.status().is_success() && advertise != Default::default() {
        response.extensions_mut().insert(advertise);
    }
    response
}

/// Every answer on a plane carries its version header, and every worker
/// answer its body envelope.
pub(super) async fn finish_answer(mut response: Response, worker: bool, header: &'static str, version: &'static str) -> Response {
    if worker && response.extensions().get::<ExactTaskOfferRefusal>().is_none() {
        response = worker_protocol_envelope(response).await;
    }
    response.headers_mut().entry(header).or_insert(HeaderValue::from_static(version));
    response
}

/// The largest worker answer whose envelope is completed here. Bigger or
/// unsized bodies pass through unchanged rather than being buffered.
const WORKER_ENVELOPE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// PHP's `WorkerProtocol::json`: every worker-plane JSON object answer
/// carries `protocol_version` and `server_capabilities`, each set only when
/// the handler left it out or null (`??=`), so a non-null value is never
/// changed (server#1001). A missing member is appended before the body's
/// closing brace, as PHP appends it, and the other bytes are kept; numbers
/// are never re-serialized.
async fn worker_protocol_envelope(response: Response) -> Response {
    use axum::body::HttpBody as _;
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    let size = response.body().size_hint().exact();
    if !json || !size.is_some_and(|size| size <= WORKER_ENVELOPE_MAX_BYTES) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, WORKER_ENVELOPE_MAX_BYTES as usize).await else {
        // An exact-sized in-memory body cannot fail to collect.
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"reason":"worker_response_unavailable"}))).into_response();
    };
    match complete_worker_envelope(&bytes) {
        Some(completed) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(completed))
        }
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

/// The body with each missing or null envelope member set, or `None` when it
/// is not a UTF-8 JSON object or already has both members.
fn complete_worker_envelope(bytes: &[u8]) -> Option<Vec<u8>> {
    // A body that is not UTF-8 is not JSON; it passes through unchanged.
    let text = std::str::from_utf8(bytes).ok()?;
    // Values are kept as their raw text and never parsed into numbers.
    let ObjectMembers(members) = serde_json::from_str(text).ok()?;
    // Each value is made only when it is set; the capabilities are a slot
    // the digest layer writes (#1916).
    let envelope: [(&str, fn() -> Value); 2] = [
        ("protocol_version", || json!(super::WORKER_PROTOCOL_VERSION)),
        ("server_capabilities", capabilities_slot),
    ];
    // As in PHP's decoded array, the last of duplicate names is the value.
    let value = |name: &str| {
        members.iter().rev().find(|(key, _)| key == name).map(|(_, raw)| raw.get())
    };
    let unset: Vec<(&str, Value)> = envelope
        .iter()
        .filter(|(name, _)| value(name).is_none_or(|raw| raw == "null"))
        .map(|(name, make)| (*name, make()))
        .collect();
    if unset.is_empty() {
        return None;
    }
    let member = |name: &str, value: &Value| format!("{}:{value}", json!(name));
    if unset.iter().all(|(name, _)| value(name).is_none()) {
        let end = text.rfind('}')?;
        let mut completed = text[..end].to_owned();
        if !members.is_empty() {
            completed.push(',');
        }
        let appended: Vec<String> = unset.iter().map(|(name, value)| member(name, value)).collect();
        completed.push_str(&appended.join(","));
        completed.push_str(&text[end..]);
        return Some(completed.into_bytes());
    }
    // An explicit null is replaced where it stands, as `??=` assigns to the
    // existing key. The members are rewritten from their raw text, so only
    // the whitespace between them changes.
    let mut rendered: Vec<String> = members
        .iter()
        .map(|(key, raw)| match unset.iter().find(|(name, _)| name == key) {
            Some((name, value)) => member(name, value),
            None => format!("{}:{}", json!(key), raw.get()),
        })
        .collect();
    rendered.extend(
        unset
            .iter()
            .filter(|(name, _)| value(name).is_none())
            .map(|(name, value)| member(name, value)),
    );
    Some(format!("{{{}}}", rendered.join(",")).into_bytes())
}

/// A JSON object's members in order, each value kept as its raw text.
pub(super) struct ObjectMembers<'a>(pub(super) Vec<(String, &'a serde_json::value::RawValue)>);

impl<'de: 'a, 'a> serde::Deserialize<'de> for ObjectMembers<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Members<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> serde::de::Visitor<'de> for Members<'a> {
            type Value = ObjectMembers<'a>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> std::result::Result<Self::Value, M::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry()? {
                    members.push(member);
                }
                Ok(ObjectMembers(members))
            }
        }
        deserializer.deserialize_map(Members(std::marker::PhantomData))
    }
}

/// PHP renders a typed external payload error through `WorkerProtocol` or
/// `ControlPlaneProtocol`, which add the route's envelope fields.
async fn typed_refusal_envelope(response: Response, route: Option<Request>, worker: bool) -> Response {
    let status = response.status();
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        return (status, Json(json!({"reason":"external_payload_unavailable"}))).into_response();
    };
    let Ok(body) = super::json_body::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let mut response = admission_error(route.unwrap_or_else(|| Request::new(Body::empty())), worker, status, body).await;
    if let Some(retry) = parts.headers.get("retry-after") {
        response.headers_mut().insert("retry-after", retry.clone());
    }
    response
}

/// The methods a named namespace may use on a route.
#[derive(Clone, Copy)]
enum Allowed {
    Any,
    Only(&'static [&'static str]),
}

const READ: Allowed = Allowed::Only(&["GET"]);
const WRITE: Allowed = Allowed::Only(&["POST"]);
const READ_WRITE: Allowed = Allowed::Only(&["GET", "POST"]);

/// What follows a family's prefix.
#[derive(Clone, Copy)]
enum Rest {
    Anything,
    NonEmpty,
    OneSegment,
}

/// Route families a named namespace may use, by prefix.
const NAMESPACE_FAMILIES: [(&str, Rest, Allowed); 10] = [
    // Runtime credentials are server-wide; the namespace only scopes a tenant.
    ("/api/runtime-credentials/", Rest::Anything, Allowed::Any),
    ("/api/external-payloads/v1/", Rest::Anything, READ),
    // The service catalog reads are namespace-scoped.
    ("/api/service-catalog/", Rest::Anything, READ),
    // Schedules are namespace-scoped rows, as in PHP.
    ("/api/schedules/", Rest::Anything, Allowed::Any),
    // Standalone activities are host runs in the requested namespace.
    ("/api/activities/", Rest::OneSegment, READ),
    // The registry is namespace-scoped state with no default-namespace selector.
    ("/api/search-attributes/", Rest::OneSegment, Allowed::Only(&["DELETE"])),
    // Deregistration deletes only the namespace's own registration.
    ("/api/workers/", Rest::OneSegment, Allowed::Only(&["GET", "DELETE"])),
    // Deployments are the namespace's own build-id rollouts.
    ("/api/deployments/", Rest::NonEmpty, READ_WRITE),
    // A bridge event acts on workflows of the requested namespace.
    ("/api/bridge-adapters/webhook/", Rest::OneSegment, WRITE),
    // Worker session visibility reads the namespace's own sessions.
    ("/api/worker-sessions/", Rest::OneSegment, READ),
];

fn named_namespace_operation(method: &str, path: &str) -> bool {
    match namespace_route(path) {
        Some(Allowed::Any) => true,
        Some(Allowed::Only(methods)) => methods.contains(&method),
        None => false,
    }
}

/// The methods a named namespace may use on `path`. Other routes are refused,
/// so unimplemented families never reach default-namespace selectors; each
/// further family needs its own shared namespace fixtures.
fn namespace_route(path: &str) -> Option<Allowed> {
    exact_namespace_route(path)
        // The catalog routes act on the namespace's own rows and calls.
        .or_else(|| (catalog_admin_route(path) || catalog_call_route(path)).then_some(Allowed::Any))
        .or_else(|| {
            NAMESPACE_FAMILIES.iter().find_map(|(prefix, shape, allowed)| {
                let rest = path.strip_prefix(prefix)?;
                let fits = match shape {
                    Rest::Anything => true,
                    Rest::NonEmpty => !rest.is_empty(),
                    Rest::OneSegment => !rest.is_empty() && !rest.contains('/'),
                };
                fits.then_some(*allowed)
            })
        })
        .or_else(|| path.strip_prefix("/api/task-queues/").and_then(task_queue_route))
        .or_else(|| path.strip_prefix("/api/workflows/").and_then(workflow_route))
        .or_else(|| path.strip_prefix("/api/worker/").and_then(worker_route))
}

fn exact_namespace_route(path: &str) -> Option<Allowed> {
    Some(match path {
        "/api/runtime-credentials" | "/api/schedules" => Allowed::Any,
        "/api/workflow-version-usage" => READ,
        "/api/workflows" | "/api/activities" | "/api/search-attributes" => READ_WRITE,
        // The metrics describe the namespace's own state, read by GET or POST.
        "/api/system/metrics" => READ_WRITE,
        // The scrape exposition reads only the requested namespace (Server #534).
        METRICS_PATH => READ,
        // An import writes into the requested namespace.
        "/api/external-payloads/v1" | "/api/storage/test" | "/api/workflows/import/embedded-v2"
        | "/api/workflows/import/waterline-v1" | "/api/workflows/import/history" => WRITE,
        "/api/task-queues"
        | "/api/deployments"
        | "/api/workers"
        | "/api/worker-sessions"
        | "/api/system/operator-metrics"
        | "/api/system/health"
        | "/api/system/operator-dashboard"
        | "/api/system/operator-dashboard/bounded"
        | "/api/system/operator-dashboard/bounded/workflow-types"
        | "/api/system/prometheus-metrics"
        | "/api/system/external-payload-cleanup"
        // The online-backup hold is server-wide; like every system route it
        // needs an admin, which native never binds to a tenant.
        | "/api/system/external-payload-backup-hold"
        // Retention reads and prunes the namespace's own runs; the activity
        // timeout scan spans namespaces in PHP too.
        | "/api/system/retention"
        | "/api/system/activity-timeouts"
        | "/api/system/repair" => READ,
        // The repair pass is server-wide in PHP too. The cleanup pass reclaims
        // only the namespace's own expired payloads.
        "/api/system/retention/pass"
        | "/api/system/activity-timeouts/pass"
        | "/api/system/repair/pass"
        | "/api/system/external-payload-cleanup/pass"
        | "/api/system/external-payload-backup-hold/acquire"
        | "/api/system/external-payload-backup-hold/renew"
        | "/api/system/external-payload-backup-hold/release" => WRITE,
        _ => return None,
    })
}

/// Task queue views, build-id cohorts and fairness are namespace-scoped reads;
/// rollout changes act on the namespace's own cohorts. An activity dispatch
/// pause (Server #577) is a row keyed by the requested namespace.
fn task_queue_route(rest: &str) -> Option<Allowed> {
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [queue, ..] if queue.is_empty() => None,
        [_] | [_, "build-ids" | "priority-fairness" | "activity-dispatch"] => Some(READ),
        [_, "staged-workflow-patches"] => Some(READ_WRITE),
        [_, "staged-workflow-patches", "activate"] => Some(WRITE),
        // Server #519: retirement inspection reads; the guarded action writes.
        [_, "retirement"] => Some(READ),
        [_, "build-ids", "promote" | "drain" | "resume"] | [_, "activity-dispatch", "pause" | "resume"] | [_, "retire"] => Some(WRITE),
        _ => None,
    }
}

fn workflow_route(rest: &str) -> Option<Allowed> {
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [_, "observation"]
        | [_, "runs", _, "observation"]
        | [_, "runs", _, "activities", _, "result"]
        // Waterline's run detail: the run list, debug view and history export.
        // Each reads the instance within the request's namespace first.
        | [_, "runs"]
        | [_, "debug"]
        | [_, "runs", _, "debug"]
        | [_, "runs", _, "history", "export"]
        | [_, "runs", _, "streams"]
        | [_, "runs", _, "streams", _]
        | [_, "message-streams"]
        | [_, "message-streams", _]
        | [_, "nexus-operations"]
        | [_, "runs", _, "nexus-operations"]
        // A retained update's receipt, read in the request's namespace.
        | [_, "updates", _]
        | [_, "runs", _, "updates", _] => Some(READ),
        // A run's durable streams are rows in the request's namespace.
        [_, "runs", _, "streams", _, "items"] => Some(READ_WRITE),
        [_, "runs", _, "streams", _, "close"] | [_, "message-streams", _, "messages"] => Some(WRITE),
        [_, "signal" | "signal-with-start" | "query" | "update", _]
        | [_, "runs", _, "signal" | "query" | "update", _]
        | [_, "repair" | "request-cancellation"]
        | [_, "runs", _, "repair" | "request-cancellation" | "redrive"] => Some(WRITE),
        [_]
        | [_, "cancel" | "terminate" | "archive"]
        | [_, "runs", _]
        | [_, "runs", _, "history" | "cancel" | "terminate" | "archive" | "activities"] => Some(Allowed::Any),
        _ => None,
    }
}

fn worker_route(rest: &str) -> Option<Allowed> {
    matches!(
        rest.split('/').collect::<Vec<_>>().as_slice(),
        ["register" | "heartbeat"]
            | ["registrations", _]
            | ["registrations", _, "deregister"]
            | ["sessions"]
            | ["sessions", _]
            | ["sessions", _, "heartbeat"]
            | ["workflow-tasks" | "activity-tasks", "poll"]
            | ["workflow-tasks" | "activity-tasks" | "query-tasks" | "update-validation-tasks", "offers"]
            | ["query-tasks", "poll"]
            | ["query-tasks", _, "complete" | "fail" | "status"]
            | ["update-validation-tasks", "poll"]
            | ["update-validation-tasks", _, "approve" | "reject"]
            | ["workflow-tasks", _, "complete" | "fail" | "history" | "heartbeat" | "deliver-cancellation"]
            | ["workflow-tasks", _, "cancellation-scopes", "open" | "prepare" | "deliver" | "checkpoint"]
            | ["workflow-tasks", _, "local-activities", "prepare" | "recover" | "checkpoint" | "checkpoint-group"]
            | ["workflow-tasks", _, "local-activities", _, "control" | "heartbeat" | "outcome" | "acknowledge-cancellation"]
            | ["activity-tasks", _, "complete" | "fail" | "heartbeat" | "status" | "renew-lease" | "acknowledge-cancellation"]
            // Provisional delivery and activity continuations act on the task
            // through the namespace-scoped task row, like the routes above.
            | ["activity-tasks", _, "admit" | "release"]
            | ["activity-tasks", _, "continuation", "history" | "complete"]
    )
    .then_some(Allowed::Any)
}

async fn list_namespaces(
    Extension(runtime): Extension<Runtime>,
    Extension(AuthenticatedPrincipal { principal }): Extension<AuthenticatedPrincipal>,
) -> Result<Json<Value>> {
    let mut listing = runtime.list_namespaces().await?;
    // A tenant-bound credential sees only its own namespace.
    if let Some(tenant) = principal.visible_tenant() {
        if let Some(namespaces) = listing["namespaces"].as_array_mut() {
            namespaces.retain(|namespace| {
                namespace["name"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(&tenant))
            });
        }
    }
    Ok(Json(listing))
}
async fn describe_namespace(
    Extension(runtime): Extension<Runtime>,
    Path(namespace): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.describe_namespace(&namespace).await?))
}
async fn update_namespace(
    Extension(runtime): Extension<Runtime>,
    Path(namespace): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.update_namespace(&namespace, body).await?))
}
/// `POST /api/namespaces/{namespace}/retention-plan` (Server #522): what a
/// proposed retention policy would change, without applying it.
async fn retention_plan(
    Extension(runtime): Extension<Runtime>,
    Path(namespace): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    let request = super::retention_plan::plan_request(&body)?;
    Ok(Json(runtime.retention_plan(&namespace, request).await?))
}

/// `POST /api/namespaces/{namespace}/retention-plan/apply` (Server #522):
/// applies a planned policy only while the plan still holds.
async fn apply_retention_plan(
    Extension(runtime): Extension<Runtime>,
    Path(namespace): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    let request = super::retention_plan::apply_request(&body)?;
    Ok(Json(runtime.apply_retention_plan(&namespace, request).await?))
}

/// The retention plan and its guarded apply.

/// The roles `principal` must hold for this request. A principal bound to a
/// tenant keeps `/api/system/*` admin-only, reads included: several system
/// reads (repair status, expired activity ids) span every namespace, so only
/// an unbound viewer or operator may make them (server#1691).
pub(super) fn principal_route_roles(
    principal: &Principal,
    method: &Method,
    path: &str,
    payload_completion: bool,
) -> &'static [&'static str] {
    if path.starts_with("/api/system/") && principal.visible_tenant().is_some() {
        &["admin"]
    } else {
        route_roles(method, path, payload_completion)
    }
}

/// The roles a request may hold, from its method and path alone. Every
/// route's row in `route-authorization.v1.json` must agree with this
/// (`tests/execution/route_policy.rs`).
#[doc(hidden)]
pub fn route_roles(method: &Method, path: &str, payload_completion: bool) -> &'static [&'static str] {
    let worker = path == "/api/worker" || path.starts_with("/api/worker/");
    let payload = path == "/api/external-payloads/v1" || path.starts_with("/api/external-payloads/v1/");
    let read = matches!(*method, Method::GET | Method::HEAD);
    if path == "/api/external-payloads/v1"
        && *method == Method::POST
        && payload_completion
    {
        &["worker"]
    } else if path == METRICS_PATH {
        // The `metrics` role reaches no other route. A tenant-bound scrape
        // reads only the namespace's aggregates.
        &["metrics", "admin"]
    } else if path == "/api/cluster/info" {
        // The Waterline UI reads discovery as well as SDKs and workers.
        &["worker", "viewer", "operator", "admin"]
    } else if payload || path == "/api/worker/register" {
        &["worker", "operator", "admin"]
    } else if worker {
        &["worker"]
    } else if read && path.starts_with("/api/system/") {
        // Diagnostic and dashboard reads (server#1691). Every system pass,
        // hold change and POST stays admin-only.
        &["viewer", "operator", "admin"]
    } else if path.starts_with("/api/workers/") && *method != Method::GET
        || path == "/api/namespaces" && *method == Method::POST
        || path == "/api/storage/test"
        // Updating or deleting a namespace, or its external storage, needs an admin.
        || path.starts_with("/api/namespaces/") && matches!(*method, Method::PUT | Method::DELETE)
        // Planning or applying a retention change needs an admin.
        || retention_plan_route(path)
        // PHP's system routes are admin-only; native admits the reads above.
        || path.starts_with("/api/system/")
        || path == "/api/runtime-credentials"
        || path.starts_with("/api/runtime-credentials/")
        // History import writes runs into the store; PHP serves it to admins.
        || path.starts_with("/api/workflows/import/")
        // Service catalog administration.
        || catalog_admin_route(path)
    {
        &["admin"]
    } else if read || *method == Method::POST && workflow_query_route(path) {
        // The read-only `viewer` role (server#1691): every read an operator
        // may make, and workflow queries, which are reads by contract.
        &["viewer", "operator", "admin"]
    } else {
        &["operator", "admin"]
    }
}

/// `POST /api/workflows/{id}/query/{name}` and its selected-run form.
fn workflow_query_route(path: &str) -> bool {
    path.strip_prefix("/api/workflows/").is_some_and(|rest| {
        matches!(rest.split('/').collect::<Vec<_>>().as_slice(),
            [workflow, "query", name] | [workflow, "runs", _, "query", name]
                if !workflow.is_empty() && !name.is_empty())
    })
}

fn retention_plan_route(path: &str) -> bool {
    path.strip_prefix("/api/namespaces/")
        .and_then(|rest| rest.strip_suffix("/retention-plan").or_else(|| rest.strip_suffix("/retention-plan/apply")))
        .is_some_and(|namespace| !namespace.is_empty() && !namespace.contains('/'))
}
/// PHP answers 207 while a committed provider deletion is still pending.
async fn delete_namespace(
    Extension(runtime): Extension<Runtime>,
    Path(namespace): Path<String>,
) -> Result<Response> {
    let body = runtime.delete_namespace(&namespace).await?;
    let pending = body["external_payload_cleanup"]["pending"].as_i64().is_some_and(|pending| pending > 0);
    let status = if pending { StatusCode::MULTI_STATUS } else { StatusCode::OK };
    Ok((status, Json(body)).into_response())
}
async fn create_namespace(
    Extension(runtime): Extension<Runtime>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    Ok((
        StatusCode::CREATED,
        Json(runtime.create_namespace(body).await?),
    ))
}

async fn storage_test(
    Extension(runtime): Extension<Runtime>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    Ok(Json(super::storage_test::storage_test(&runtime, body).await?))
}

async fn list_runtime_credentials(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    Ok(Json(runtime.list_runtime_credentials().await?))
}

async fn show_runtime_credential(
    Extension(runtime): Extension<Runtime>,
    Path(credential_id): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.show_runtime_credential(&credential_id).await?))
}

async fn upsert_runtime_credential(
    Extension(runtime): Extension<Runtime>,
    Path(credential_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    let (status, body) = runtime.upsert_runtime_credential(&credential_id, body).await?;
    Ok((status, Json(body)))
}

async fn rotate_runtime_credential(
    Extension(runtime): Extension<Runtime>,
    Path(credential_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.rotate_runtime_credential(&credential_id, body).await?))
}

async fn revoke_runtime_credential(
    Extension(runtime): Extension<Runtime>,
    Path(credential_id): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.revoke_runtime_credential(&credential_id).await?))
}

async fn list_search_attributes(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    Ok(Json(runtime.list_search_attributes().await?))
}
async fn create_search_attribute(
    Extension(runtime): Extension<Runtime>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    Ok((
        StatusCode::CREATED,
        Json(runtime.create_search_attribute(body).await?),
    ))
}
async fn delete_search_attribute(
    Extension(runtime): Extension<Runtime>,
    Path(name): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.delete_search_attribute(&name).await?))
}

/// The retry delay a transient runtime credential lookup failure advertises.
const CREDENTIAL_RETRY_AFTER_SECONDS: u64 = 1;

pub(super) async fn admission_error(
    request: Request,
    worker: bool,
    status: StatusCode,
    mut body: Value,
) -> Response {
    let (header, version) = if worker {
        body["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
        body["server_capabilities"] = capabilities_slot();
        ("x-durable-workflow-protocol-version", super::WORKER_PROTOCOL_VERSION)
    } else {
        body = super::control_plane::admission_response(request, body).await;
        ("x-durable-workflow-control-plane-version", "2")
    };
    let mut response = (status, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header, HeaderValue::from_static(version));
    response
}

/// PHP's `EnforceStorageAdmission`: under storage pressure a request is
/// refused before its handler unless its class still runs in that state.
async fn storage_admission_guard(State(runtime): State<Runtime>, request: Request, next: Next) -> Response {
    use super::storage_admission::{self as admission, Admission};
    let class = admission::classify_request(request.method(), request.uri().path(), request.headers());
    if class == Admission::Always {
        return next.run(request).await;
    }
    let snapshot = runtime.storage_admission().snapshot();
    if admission::admits(class, &snapshot) {
        return next.run(request).await;
    }
    let path = request.uri().path();
    let worker = path == "/api/worker" || path.starts_with("/api/worker/");
    let (request, poll_request_id) = if class == Admission::Poll {
        let (parts, body) = request.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap_or_default();
        let poll_request_id = serde_json::from_slice::<Value>(&bytes).ok()
            .and_then(|body| body.get("poll_request_id").and_then(Value::as_str).map(str::to_owned));
        (Request::from_parts(parts, axum::body::Body::from(bytes)), poll_request_id)
    } else {
        (request, None)
    };
    let body = admission::refusal(&snapshot, class, poll_request_id.as_deref());
    let mut response = admission_error(request, worker, StatusCode::SERVICE_UNAVAILABLE, body).await;
    response.headers_mut().insert("retry-after", HeaderValue::from(admission::RETRY_AFTER_SECONDS));
    response
}

async fn health(Extension(runtime): Extension<Runtime>) -> Response {
    let database = runtime.database_live().await;
    (if database { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE },
        Json(json!({"status": if database { "serving" } else { "degraded" }, "checks": {"database": database}}))).into_response()
}

async fn ready(Extension(runtime): Extension<Runtime>) -> Response {
    let database_ready = runtime.schema_ready().await;
    let mut database = json!({"status": if database_ready { "ok" } else { "failed" },
        "mode": "schema_read", "write_capacity_verified": false});
    // As PHP does, only a reachable database reports what its TLS guarantees.
    if database_ready {
        database["tls"] = crate::database_tls::current();
    }
    let mut checks = json!({"database": database});
    // Storage pressure makes the server not ready for new work (#951).
    let storage = runtime.storage_admission().snapshot();
    if storage.enabled {
        checks["storage_admission"] = storage.describe();
    }
    let ready = database_ready && storage.accepts_new_work();
    (
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        {
            let (development, qualification) = super::cluster_info::build_identity();
            Json(json!({
            "status": if ready { "ready" } else { "not_ready" }, "development": development,
            "checks": checks,
            "qualification": qualification}))
        },
    )
        .into_response()
}

/// The namespace cluster info describes: the X-Namespace header, else the
/// `namespace` query selector, else the default. Like PHP, it need not exist.
fn discovery_namespace(headers: &axum::http::HeaderMap, uri: &axum::http::Uri) -> String {
    if let Some(header) = headers.get("x-namespace") {
        return header.to_str().unwrap_or("").to_ascii_lowercase();
    }
    Query::<std::collections::HashMap<String, String>>::try_from_uri(uri)
        .ok()
        .and_then(|Query(fields)| fields.get("namespace").cloned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "default".to_owned())
        .to_ascii_lowercase()
}

async fn cluster(
    Extension(runtime): Extension<Runtime>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> Result<Json<Value>> {
    let auth_composition: Value = serde_json::from_str(include_str!("auth-composition.v1.json"))
        .expect("valid bundled carrier auth composition contract");
    // Published PHP's `PrincipalAttributionContract::manifest()`, identical in
    // Server 2.5.14, 2.10.0 and 2.11.0. Native records the authenticated
    // principal as it describes. Its `host_runner_contract` names the native
    // runners; the PHP-stack runner it named was retired in server#1727.
    let principal_attribution: Value =
        serde_json::from_str(include_str!("principal-attribution-contract.v2.json"))
            .expect("valid bundled principal attribution contract");
    // Server 2.11.1's service catalog read contract. Native serves its eight
    // reads; the SDK requires this advertisement before calling them.
    let service_catalog: Value =
        serde_json::from_str(include_str!("service-catalog-read-contract.v1.json"))
            .expect("valid bundled service catalog read contract");
    // Runtime external payload discovery, as SDKs read it before an upload.
    let namespace = runtime.in_namespace(&discovery_namespace(&headers, &uri)).namespace_discovery().await?;
    let limits = super::payload_discovery::limits()?;
    let structural_limits = runtime.cluster_structural_limits(&metrics_config(&runtime)).await?;
    let request_contract = super::visibility::request_contract();
    let client_compatibility = super::cluster_info::client_compatibility(&auth_composition, &request_contract);
    let mut control_capabilities = super::cluster_info::capabilities();
    super::avro_json_ingress::advertise(&runtime, &mut control_capabilities);
    // Server #2017: every worker answer but a registration's carries the same
    // object, whatever the worker's protocol version: the base capabilities
    // with the advertised projections. A digest string names it. The
    // `server_capabilities` below is the full set a worker can negotiate at
    // registration, a superset of it.
    let advertise = runtime.advertised_projections();
    let answer_capabilities = advertise.capabilities();
    let answer_capabilities_digest = advertise.digest();
    let mut worker_capabilities = answer_capabilities.clone();
    if runtime.workflow_turn_negotiation() {
        worker_capabilities[super::workflow_turns::CAPABILITY] = super::workflow_turns::descriptor();
        worker_capabilities[super::workflow_turns::CHILD_INPUT_CAPABILITY] = super::workflow_turns::descriptor();
        worker_capabilities[super::workflow_turns::OUTCOME_INPUT_CAPABILITY] = super::workflow_turns::descriptor();
        worker_capabilities[super::workflow_turns::GROUP_INPUT_CAPABILITY] = super::workflow_turns::descriptor();
        worker_capabilities[super::workflow_turns::PATCH_CAPABILITY] = super::workflow_turns::descriptor();
    }
    if runtime.workflow_turn_mode().reads_sdk_behavior_flags() {
        worker_capabilities[super::sdk_behavior_flags::READER_CAPABILITY] = super::workflow_turns::descriptor();
    }
    if runtime.workflow_turn_mode().sdk_behavior_flag_authoring() {
        worker_capabilities[super::sdk_behavior_flags::AUTHORING_CAPABILITY] = super::workflow_turns::descriptor();
    }
    if runtime.observability_context_enabled() {
        worker_capabilities[super::observability_context::FIELD] = super::observability_context::capability();
    }
    super::failure_causes::advertise(&runtime, &mut worker_capabilities);
    Ok(Json(
        json!({"version": super::cluster_info::version(), "implementation": "rust", "development": super::cluster_info::build_identity().0,
        "capabilities": control_capabilities, "structural_limits": structural_limits,
        "discovery": super::cluster_info::discovery(), "native_unqualified": super::cluster_info::unqualified(),
        "server_id": super::payload_discovery::server_id(), "default_namespace": "default",
        "namespace": namespace, "limits": limits,
        "supported_sdk_versions": super::cluster_info::supported_sdk_versions(),
        "client_compatibility": client_compatibility,
        "control_plane": {"version": "2", "request_contract": request_contract},
        "worker_protocol": {"version": super::WORKER_PROTOCOL_VERSION, "server_capabilities": worker_capabilities,
            "answer_capabilities": answer_capabilities, "answer_capabilities_digest": answer_capabilities_digest,
            "worker_runtimes": super::worker_admission::worker_runtimes(),
            "negotiation": super::cluster_info::worker_protocol_negotiation()},
        "auth_composition_contract": auth_composition,
        "principal_attribution_contract": principal_attribution,
        "service_catalog_read_contract": service_catalog,
        "nexus_contract": super::cluster_info::nexus_contract(),
        "message_streams_contract": super::message_streams::manifest(),
        "payload_codec": "avro", "qualified_for_php_takeover": false}),
    ))
}

async fn activity_result(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, run_id, activity_id)): Path<(String, String, String)>,
) -> Result<Json<Value>> {
    Ok(Json(
        runtime
            .activity_result(&workflow_id, &run_id, &activity_id)
            .await?,
    ))
}

/// The operation fields PHP records in a command context, without nulls;
/// `[]` when there are none.
fn metadata(fields: &[(&str, Option<Value>)]) -> Value {
    let fields: serde_json::Map<String, Value> = fields
        .iter()
        .filter_map(|(name, value)| value.clone().filter(|value| !value.is_null()).map(|value| ((*name).to_owned(), value)))
        .collect();
    if fields.is_empty() { json!([]) } else { Value::Object(fields) }
}

fn present(body: &Value, field: &str) -> Option<Value> {
    body.get(field).filter(|value| !value.is_null()).cloned()
}

/// `POST /api/workflows/{workflow_id}/message-streams/{stream_name}/messages`.
async fn append_message(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, stream)): Path<(String, String)>,
    body: ControlBody<MessageStreamAppend>,
) -> Result<(StatusCode, Json<Value>)> {
    let super::memo_json::StartBody(body) = body.0;
    let normalized = super::laravel_rules::normalize(&body);
    let context = request.context(&body, &workflow_id, "message_stream_append", metadata(&[
        ("stream_name", Some(json!(stream))),
        ("message_id", present(&normalized, "message_id")),
        ("request_id", present(&normalized, "request_id")),
    ]));
    let (status, response) = runtime.append_message(&workflow_id, &stream, body, context).await?;
    Ok((status, Json(response)))
}

/// `GET /api/workflows/{workflow_id}/message-streams`.
async fn list_message_streams(
    Extension(runtime): Extension<Runtime>,
    Path(workflow_id): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.message_streams(&workflow_id, None).await?))
}

/// `GET /api/workflows/{workflow_id}/message-streams/{stream_name}`.
async fn show_message_stream(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, stream)): Path<(String, String)>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.message_streams(&workflow_id, Some(&stream)).await?))
}

fn signal_context(request: &CommandRequest, body: &Value, workflow_id: &str, name: &str) -> Value {
    request.context(body, workflow_id, "signal", metadata(&[
        ("request_id", present(body, "request_id")),
        ("signal_name", Some(json!(name))),
    ]))
}

fn update_context(request: &CommandRequest, body: &Value, workflow_id: &str, name: &str) -> Value {
    request.context(body, workflow_id, "update", metadata(&[
        ("request_id", present(body, "request_id")),
        ("update_name", Some(json!(name))),
        ("wait_for", Some(present(body, "wait_for").unwrap_or(json!("accepted")))),
    ]))
}

async fn start(
    Extension(runtime): Extension<Runtime>,
    command: CommandRequest,
    Json(super::memo_json::StartBody(mut body)): Json<super::memo_json::StartBody>,
) -> Result<(StatusCode, Json<Value>)> {
    let observability_context = super::observability_context::take(&mut body);
    // PHP names the target `pending` until the start assigns an id.
    let target = body["workflow_id"].as_str().filter(|id| !id.is_empty()).unwrap_or("pending");
    let queue = body.get("task_queue").filter(|queue| !queue.is_null()).cloned().unwrap_or(json!("default"));
    let context = command.context(&body, target, "start", metadata(&[
        ("workflow_type", body.get("workflow_type").cloned()),
        ("task_queue", Some(queue)),
        ("duplicate_policy", body.get("duplicate_policy").cloned()),
    ]));
    let workflow_id = body["workflow_id"].as_str().unwrap_or("").to_owned();
    let result = runtime.start_with_observability_context(body, Some(context), observability_context).await.map_err(|error| {
        super::control_plane::Operation::Start.refusal(error, &workflow_id, None)
    })?;
    // Clients such as the CLI require the control-plane contract on every
    // start response, as PHP sends it.
    let status = match result["outcome"].as_str() {
        Some("started_new") => StatusCode::CREATED,
        Some("rejected_duplicate") => StatusCode::CONFLICT,
        _ => StatusCode::OK,
    };
    Ok((status, Json(super::control_plane::Operation::Start.response(result))))
}

/// `POST /api/bridge-adapters/webhook/{adapter}`. PHP validates the body
/// itself, so a body that is not a JSON object reads as an empty one.
async fn bridge_webhook(
    Extension(runtime): Extension<Runtime>,
    command: CommandRequest,
    Path(adapter): Path<String>,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    let body = super::json_body::from_slice::<Value>(&body).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
    let (status, answer) = super::bridge_adapters::webhook(&runtime, &command, &adapter, body).await?;
    Ok((status, Json(answer)))
}

/// `POST /api/workflows/import/embedded-v2`. The controller reads the body
/// and the query string itself, as Laravel's request input.
async fn import_embedded_v2(
    Extension(runtime): Extension<Runtime>,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    import_workflow_history(runtime, uri, body, super::history_export::Revision::Legacy).await
}

async fn import_history_v3(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    if request.principal().method == "none" {
        return Err(refuse(StatusCode::FORBIDDEN, "history_import_requires_admin_identity"));
    }
    import_workflow_history(runtime, uri, body, super::history_export::Revision::WorkflowTurns).await
}

async fn import_workflow_history(
    runtime: Runtime,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
    revision: super::history_export::Revision,
) -> Result<(StatusCode, Json<Value>)> {
    let query: Vec<(String, String)> = uri
        .query()
        .map(|query| form_urlencoded::parse(query.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    let (status, answer) = runtime.import_history(body, &query, revision).await?;
    Ok((status, Json(answer)))
}

/// `POST /api/workflows/import/waterline-v1`.
async fn import_waterline_v1(
    Extension(runtime): Extension<Runtime>,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    let (status, answer) = runtime.import_waterline_v1(&body).await?;
    Ok((status, Json(answer)))
}

/// `POST /api/activities`: a standalone activity in its own host run.
async fn start_activity(
    Extension(runtime): Extension<Runtime>,
    command: CommandRequest,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    // PHP names the target `pending` until the start assigns an id.
    let trimmed = |field: &str| body[field].as_str().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned);
    let target = trimmed("activity_id").unwrap_or_else(|| "pending".into());
    let queue = trimmed("task_queue").unwrap_or_else(|| "default".into());
    let context = command.context(&body, &target, "standalone_activity_start", metadata(&[
        ("activity_type", trimmed("activity_type").map(Value::from)),
        ("task_queue", Some(json!(queue))),
        ("duplicate_policy", body.get("duplicate_policy").cloned()),
    ]));
    let started = runtime.start_standalone_activity(body, context).await?;
    // A running activity returned under `use-existing` is 200, as a workflow
    // start's existing run is; a new run is 201 (Server #590).
    let status = if started["outcome"] == "returned_existing_active" { StatusCode::OK } else { StatusCode::CREATED };
    Ok((status, Json(started)))
}

async fn show_activity(
    Extension(runtime): Extension<Runtime>,
    Path(activity_id): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.standalone_activity(&activity_id).await?))
}

async fn list_activities(
    Extension(runtime): Extension<Runtime>,
    Query(query): Query<std::collections::BTreeMap<String, String>>,
) -> Result<Json<Value>> {
    let query = Value::Object(query.into_iter().map(|(key, value)| (key, Value::String(value))).collect());
    Ok(Json(runtime.standalone_activities(query).await?))
}

async fn list_workflows(
    Extension(runtime): Extension<Runtime>,
    Query(query): Query<super::visibility::VisibilityQuery>,
) -> Result<Json<Value>> {
    Ok(Json(runtime.list_workflows(query.validate()?).await?))
}

async fn version_usage(
    Extension(runtime): Extension<Runtime>,
    query: std::result::Result<Query<super::version_usage::Query>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Value>> {
    let Query(query) = query.map_err(|_| super::version_usage::invalid("query", "The version-usage query parameters are invalid."))?;
    Ok(Json(runtime.version_usage(query.validate(&runtime.token)?).await?))
}

async fn describe_current(
    Extension(runtime): Extension<Runtime>,
    Path(workflow_id): Path<String>,
) -> Result<Json<Value>> {
    let body = runtime
        .describe(&workflow_id, None)
        .await
        .map_err(|error| {
            super::control_plane::Operation::Describe.refusal(error, &workflow_id, None)
        })?;
    Ok(Json(
        super::control_plane::Operation::Describe.response(body),
    ))
}

/// `GET /api/workflows/{workflow_id}/nexus-operations`.
async fn nexus_operations_current(
    Extension(runtime): Extension<Runtime>,
    Path(workflow_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    nexus_operations(runtime, &workflow_id, None, query).await
}

/// `GET /api/workflows/{workflow_id}/runs/{run_id}/nexus-operations`.
async fn nexus_operations_run(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    nexus_operations(runtime, &workflow_id, Some(&run_id), query).await
}

async fn nexus_operations(
    runtime: Runtime,
    workflow_id: &str,
    run_id: Option<&str>,
    query: std::collections::HashMap<String, String>,
) -> Result<Json<Value>> {
    let limit = super::nexus_operations::list_limit(query.get("limit").map(String::as_str));
    let calls = runtime.nexus_operations(workflow_id, run_id, limit).await?;
    Ok(Json(super::nexus_operations::listing(workflow_id, run_id, runtime.namespace(), limit, calls)))
}

/// `GET /api/workflows/{workflow_id}/runs`: one page of runs (Server #1691).
async fn list_runs(
    Extension(runtime): Extension<Runtime>,
    Path(workflow): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    let operation = || super::control_plane::Operation::ListRuns;
    let page = super::continuations::RunPage::requested(&query)
        .map_err(|error| operation().refusal(error, &workflow, None))?;
    let runs = runtime
        .list_runs(&workflow, &page)
        .await
        .map_err(|error| operation().refusal(error, &workflow, None))?;
    Ok(Json(operation().response(runs)))
}

async fn close(
    runtime: Runtime,
    request: CommandRequest,
    command: TerminalCommand,
    workflow_id: &str,
    run_id: Option<&str>,
    mut body: Value,
) -> Result<(StatusCode, Json<Value>)> {
    let operation = || match command {
        TerminalCommand::Cancel => super::control_plane::Operation::Cancel,
        TerminalCommand::Terminate => super::control_plane::Operation::Terminate,
    };
    let name = match command {
        TerminalCommand::Cancel => {
            super::observability_context::take(&mut body);
            "cancel"
        }
        TerminalCommand::Terminate => "terminate",
    };
    let context = request.context(&body, workflow_id, name, metadata(&[
        ("request_id", present(&body, "request_id")),
        ("reason", present(&body, "reason")),
    ]));
    let (status, response) = runtime
        .close_workflow(command, workflow_id, run_id, body, Some(context))
        .await
        .map_err(|error| operation().refusal(error, workflow_id, run_id))?;
    Ok((status, Json(operation().response(response))))
}

/// `POST /api/workflows/{id}/archive` and its run-targeted route.
async fn archive(
    runtime: Runtime,
    request: CommandRequest,
    workflow_id: &str,
    run_id: Option<&str>,
    body: Value,
) -> Result<(StatusCode, Json<Value>)> {
    let operation = || super::control_plane::Operation::Archive;
    let context = request.context(&body, workflow_id, "archive", metadata(&[
        ("request_id", present(&body, "request_id")),
        ("reason", present(&body, "reason")),
    ]));
    let (status, response) = runtime
        .archive_workflow(workflow_id, run_id, body, context)
        .await
        .map_err(|error| operation().refusal(error, workflow_id, run_id))?;
    Ok((status, Json(operation().response(response))))
}

/// `POST /api/workflows/{id}/runs/{run}/redrive`.
async fn redrive_run(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    let operation = || super::control_plane::Operation::Redrive;
    let context = request.context(&body, &workflow_id, "redrive", metadata(&[
        ("request_id", present(&body, "request_id")),
        ("continued_from_run_id", Some(json!(run_id))),
    ]));
    let (status, response) = runtime
        .redrive_run(&workflow_id, &run_id, body, context)
        .await
        .map_err(|error| operation().refusal(error, &workflow_id, Some(&run_id)))?;
    Ok((status, Json(operation().response(response))))
}

async fn archive_current(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(workflow_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    archive(runtime, request, &workflow_id, None, body).await
}

async fn archive_run(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    archive(runtime, request, &workflow_id, Some(&run_id), body).await
}

async fn cancel_current(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(workflow_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    close(runtime, request, TerminalCommand::Cancel, &workflow_id, None, body).await
}

async fn terminate_current(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(workflow_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    close(
        runtime,
        request,
        TerminalCommand::Terminate,
        &workflow_id,
        None,
        body,
    )
    .await
}

async fn repair_current(
    Extension(runtime): Extension<Runtime>,
    Path(workflow_id): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<Value>)> {
    let (body, context) = super::task_repair_http::request(request, &workflow_id).await?;
    let (status, response) = runtime
        .repair_workflow(&workflow_id, None, body, context)
        .await
        .map_err(|error| {
            super::control_plane::Operation::Repair.refusal(error, &workflow_id, None)
        })?;
    Ok((status, Json(super::control_plane::Operation::Repair.response(response))))
}

/// Laravel's `$request->boolean('include_last_event_payload')`.
fn include_last_event_payload(query: &std::collections::HashMap<String, String>) -> bool {
    query
        .get("include_last_event_payload")
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "on" | "yes"))
}

async fn debug_current(
    Extension(runtime): Extension<Runtime>,
    Path(workflow_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    let response = runtime
        .run_diagnostics(&workflow_id, None, include_last_event_payload(&query))
        .await
        .map_err(|error| {
            super::control_plane::Operation::Debug.refusal(error, &workflow_id, None)
        })?;
    Ok(Json(
        super::control_plane::Operation::Debug.response(response),
    ))
}

async fn debug_run(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    let response = runtime
        .run_diagnostics(&workflow_id, Some(&run_id), include_last_event_payload(&query))
        .await
        .map_err(|error| {
            super::control_plane::Operation::Debug.refusal(error, &workflow_id, Some(&run_id))
        })?;
    Ok(Json(
        super::control_plane::Operation::Debug.response(response),
    ))
}

async fn repair_run(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, run_id)): Path<(String, String)>,
    request: Request,
) -> Result<(StatusCode, Json<Value>)> {
    let (body, context) = super::task_repair_http::request(request, &workflow_id).await?;
    let (status, response) = runtime
        .repair_workflow(&workflow_id, Some(&run_id), body, context)
        .await
        .map_err(|error| {
            super::control_plane::Operation::Repair.refusal(error, &workflow_id, Some(&run_id))
        })?;
    Ok((status, Json(super::control_plane::Operation::Repair.response(response))))
}

async fn cancel_run(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    close(
        runtime,
        request,
        TerminalCommand::Cancel,
        &workflow_id,
        Some(&run_id),
        body,
    )
    .await
}

async fn terminate_run(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    close(
        runtime,
        request,
        TerminalCommand::Terminate,
        &workflow_id,
        Some(&run_id),
        body,
    )
    .await
}

async fn request_cancellation_current(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(workflow_id): Path<String>,
    Json(mut body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    let trace_parent = runtime.take_command_trace_parent(&mut body);
    let context = request.context(&body, &workflow_id, "request_cancellation", json!([]));
    let (status, response) = runtime
        .request_cancellation(&workflow_id, None, body, Some(context), trace_parent.as_deref())
        .await?;
    Ok((status, Json(response)))
}

async fn request_cancellation_run(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Json(mut body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    let trace_parent = runtime.take_command_trace_parent(&mut body);
    let context = request.context(&body, &workflow_id, "request_cancellation", json!([]));
    let (status, response) = runtime
        .request_cancellation(&workflow_id, Some(&run_id), body, Some(context), trace_parent.as_deref())
        .await?;
    Ok((status, Json(response)))
}

async fn signal_current(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, name)): Path<(String, String)>,
    body: ControlBody<CurrentRun>,
) -> Result<(StatusCode, Json<Value>)> {
    let super::memo_json::StartBody(mut body) = body.0;
    let trace_parent = runtime.take_command_trace_parent(&mut body);
    let context = signal_context(&request, &body, &workflow_id, &name);
    let response = runtime
        .signal_with_trace(&workflow_id, None, &name, body, Some(context), trace_parent.as_deref())
        .await
        .map_err(|error| {
            super::control_plane::Operation::Signal(&name).refusal(error, &workflow_id, None)
        })?;
    Ok((
        StatusCode::ACCEPTED,
        Json(super::control_plane::Operation::Signal(&name).response(response)),
    ))
}

/// `POST /api/workflows/{workflow_id}/signal-with-start/{signal_name}`
/// (Server #1133): starts or reuses the instance's run and admits one signal
/// on it atomically. Native only; published PHP has no such route.
async fn signal_with_start(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, name)): Path<(String, String)>,
    body: ControlBody<SignalWithStart>,
) -> Result<(StatusCode, Json<Value>)> {
    let super::memo_json::StartBody(mut body) = body.0;
    super::observability_context::take(&mut body);
    let queue = body.get("task_queue").filter(|queue| !queue.is_null()).cloned().unwrap_or(json!("default"));
    let context = request.context(&body, &workflow_id, "signal_with_start", metadata(&[
        ("workflow_type", body.get("workflow_type").cloned()),
        ("task_queue", Some(queue)),
        ("duplicate_policy", Some(present(&body, "duplicate_policy").unwrap_or(json!("use-existing")))),
        ("closed_run_policy", Some(present(&body, "closed_run_policy").unwrap_or(json!("reject")))),
        ("request_id", present(&body, "request_id")),
        ("signal_name", Some(json!(name))),
    ]));
    let operation = || super::control_plane::Operation::SignalWithStart(&name);
    let (status, response) = runtime
        .signal_with_start(&workflow_id, &name, body, context)
        .await
        .map_err(|error| operation().refusal(error, &workflow_id, None))?;
    Ok((status, Json(operation().response(response))))
}

async fn update_current(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, name)): Path<(String, String)>,
    body: ControlBody<Update>,
) -> Result<(StatusCode, Json<Value>)> {
    let super::memo_json::StartBody(mut body) = body.0;
    let trace_parent = runtime.take_command_trace_parent(&mut body);
    let context = update_context(&request, &body, &workflow_id, &name);
    let (status, result) = runtime
        .update_workflow(&workflow_id, None, &name, body, Some(context), trace_parent.as_deref())
        .await
        .map_err(|error| super::control_plane::Operation::Update(&name).refusal(error, &workflow_id, None))?;
    Ok((status, Json(result)))
}

async fn read_update(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, update_id)): Path<(String, String)>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<(StatusCode, Json<Value>)> {
    let query = Value::Object(query.into_iter().map(|(field, value)| (field, Value::String(value))).collect());
    let (status, result) = runtime.read_update(&workflow_id, None, &update_id, &query).await?;
    Ok((status, Json(result)))
}

/// `GET /api/workflows/{workflow_id}/runs/{run_id}/updates/{update_id}`: the
/// instance read, limited to one run's updates (Server #1691).
async fn read_run_update(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, run_id, update_id)): Path<(String, String, String)>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<(StatusCode, Json<Value>)> {
    let query = Value::Object(query.into_iter().map(|(field, value)| (field, Value::String(value))).collect());
    let (status, result) = runtime.read_update(&workflow_id, Some(&run_id), &update_id, &query).await?;
    Ok((status, Json(result)))
}

async fn update_run(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, run_id, name)): Path<(String, String, String)>,
    body: ControlBody<SelectedRunUpdate>,
) -> Result<(StatusCode, Json<Value>)> {
    let super::memo_json::StartBody(mut body) = body.0;
    let trace_parent = runtime.take_command_trace_parent(&mut body);
    let context = update_context(&request, &body, &workflow_id, &name);
    let (status, result) = runtime
        .update_workflow(&workflow_id, Some(&run_id), &name, body, Some(context), trace_parent.as_deref())
        .await
        .map_err(|error| {
            super::control_plane::Operation::Update(&name).refusal(error, &workflow_id, Some(&run_id))
        })?;
    Ok((status, Json(result)))
}

async fn signal_run(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, run_id, name)): Path<(String, String, String)>,
    body: ControlBody<SelectedRun>,
) -> Result<(StatusCode, Json<Value>)> {
    let super::memo_json::StartBody(mut body) = body.0;
    let trace_parent = runtime.take_command_trace_parent(&mut body);
    let context = signal_context(&request, &body, &workflow_id, &name);
    let response = runtime
        .signal_with_trace(&workflow_id, Some(&run_id), &name, body, Some(context), trace_parent.as_deref())
        .await
        .map_err(|error| {
            super::control_plane::Operation::Signal(&name).refusal(
                error,
                &workflow_id,
                Some(&run_id),
            )
        })?;
    Ok((
        StatusCode::ACCEPTED,
        Json(super::control_plane::Operation::Signal(&name).response(response)),
    ))
}

async fn describe_run(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, run_id)): Path<(String, String)>,
) -> Result<Json<Value>> {
    let mut body = runtime
        .describe(&workflow_id, Some(&run_id))
        .await
        .map_err(|error| {
            super::control_plane::Operation::DescribeRun.refusal(error, &workflow_id, Some(&run_id))
        })?;
    // Server #1598 (W3): a ready workflow task no strict worker will be
    // offered, while the workflow phase is on.
    if let Some(limits) = runtime.strict_workflow_limits() {
        let marked = runtime.strict_workflow_marks(Some(&run_id), None).await?.into_iter()
            .find_map(|(task_id, payload)| super::avro_json_strict::view(&payload, limits).map(|mut view| {
                view["task_id"] = json!(task_id);
                view
            }));
        if let Some(view) = marked {
            body["avro_json_strict"] = json!({"workflow_task": view});
        }
    }
    Ok(Json(
        super::control_plane::Operation::DescribeRun.response(body),
    ))
}

#[derive(Deserialize)]
struct HistoryQuery {
    page_size: Option<i64>,
    next_page_token: Option<String>,
    wait_new_event: Option<String>,
    #[serde(flatten)]
    other: std::collections::HashMap<String, String>,
}

/// `GET /api/workflows/{workflow_id}/runs/{run_id}/activities`: one page of
/// the run's activity metadata (Server #1691).
async fn activities(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    let page = super::activity_metadata_read::ActivityPage::requested(&query)?;
    let mut answer = runtime.activities(&workflow_id, &run_id, &page).await?;
    // Server #1598: a pending activity no strict worker will be offered.
    if let Some(limits) = runtime.strict_limits() {
        let marks = runtime.strict_marks(Some(&run_id), None).await?;
        for entry in answer["activities"].as_array_mut().into_iter().flatten() {
            let view = marks.iter().find(|(id, _)| entry["id"] == id.as_str())
                .and_then(|(_, payload)| super::avro_json_strict::view(payload, limits));
            if let Some(view) = view {
                entry["avro_json_strict"] = view;
            }
        }
    }
    Ok(Json(answer))
}

#[derive(Deserialize)]
struct HistoryExportQuery {
    schema: Option<String>,
    schema_version: Option<String>,
    download: Option<String>,
}

/// `HistoryController::export`: the run's replay bundle. `download=1` adds
/// `Content-Disposition: attachment`, so a plain browser link saves the
/// bundle instead of opening it (Server #1691); the body is unchanged.
async fn history_export(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Query(query): Query<HistoryExportQuery>,
) -> Result<Response> {
    let download = match query.download.as_deref().map(str::trim) {
        None | Some("" | "0" | "false") => false,
        Some("1" | "true") => true,
        Some(_) => return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_download")),
    };
    let bundle = runtime.history_export(&workflow_id, &run_id, query.schema.as_deref(), query.schema_version.as_deref()).await.map_err(|error| {
        super::control_plane::Operation::History.refusal(error, &workflow_id, Some(&run_id))
    })?;
    let mut response = Json(bundle).into_response();
    if download {
        response.headers_mut().insert(
            axum::http::header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&export_disposition(&workflow_id, &run_id)).expect("an ASCII header value"),
        );
    }
    Ok(response)
}

/// The export's attachment header: `<workflow>-<run>-history.json`, as an
/// ASCII `filename` with every other byte replaced by `_`, and the exact name
/// as RFC 8187 `filename*`.
fn export_disposition(workflow_id: &str, run_id: &str) -> String {
    let name = format!("{workflow_id}-{run_id}-history.json");
    let plain: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

async fn history(
    Extension(runtime): Extension<Runtime>,
    Path((workflow_id, run_id)): Path<(String, String)>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Value>> {
    let page_size = query.page_size.unwrap_or(100);
    if !(1..=1000).contains(&page_size) {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_page_size",
        ));
    }
    // Match the current public history cursor's sequence/base64 contract.
    let after = decode_cursor(query.next_page_token.as_deref());
    use super::laravel_validation::{self as validation, Rule};
    // A bracketed value is an array in PHP, which the nullable boolean rule refuses.
    let wait = if query.other.keys().any(|key| key.starts_with("wait_new_event[")) {
        json!([])
    } else {
        validation::normalized(Some(&json!(query.wait_new_event))).unwrap_or_default()
    };
    let errors = validation::rule_errors(
        &json!({"wait_new_event": wait}),
        &[("wait_new_event", &[Rule::Nullable, Rule::Boolean])],
        |_, _| None,
    );
    if let Some(error) = validation::failure_messages(errors) {
        return Err(error);
    }
    let wait_seconds = if wait.as_str() == Some("1") { runtime.worker_poll_wait() } else { 0 };
    let body = runtime
        .history(&workflow_id, &run_id, after, page_size, wait_seconds)
        .await
        .map_err(|error| {
            super::control_plane::Operation::History.refusal(error, &workflow_id, Some(&run_id))
        })?;
    Ok(Json(
        super::control_plane::Operation::History.response(body),
    ))
}

pub(super) fn decode_cursor(token: Option<&str>) -> i64 {
    token
        .and_then(|v| STANDARD.decode(v).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|n| *n >= 0)
        .unwrap_or(0)
}

async fn task_history(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    let pages = runtime.history_pages();
    let request = body.clone();
    let answer = runtime.task_history(&task_id, body, pages, request_protocol(&headers)?).await?;
    let page = super::avro_json_workflow_egress::Page::requested(&task_id, &request);
    Ok(workflow_task_response(&runtime, &headers, &request, super::avro_json_workflow_egress::Surface::History,
        StatusCode::OK, answer, page).await)
}

async fn register(
    Extension(runtime): Extension<Runtime>,
    headers: HeaderMap,
    Json(raw): Json<Value>,
) -> Result<Response> {
    let protocol = request_protocol(&headers)?;
    let mut body = super::worker_admission::normalize_registration(&raw, protocol.trim())
        .map_err(worker_refusal)?;
    let turns = runtime.workflow_turn_negotiation() && protocol.trim() == super::WORKER_PROTOCOL_VERSION
        && super::workflow_turns::supported(&raw["capability_manifest"]);
    let child_inputs = turns && super::workflow_turns::child_inputs_supported(&raw["capability_manifest"]);
    let group_inputs = turns && super::workflow_turns::group_inputs_supported(&raw["capability_manifest"]);
    let outcome_inputs = turns && super::workflow_turns::outcome_inputs_supported(&raw["capability_manifest"]);
    let flag_reader = turns && runtime.workflow_turn_mode().reads_sdk_behavior_flags()
        && super::sdk_behavior_flags::reader_supported(&raw["capability_manifest"]);
    let mut patches = false;
    if turns {
        body["capability_manifest"][super::workflow_turns::CAPABILITY] = super::workflow_turns::descriptor();
        if child_inputs {
            body["capability_manifest"][super::workflow_turns::CHILD_INPUT_CAPABILITY] = super::workflow_turns::descriptor();
        }
        if group_inputs {
            body["capability_manifest"][super::workflow_turns::GROUP_INPUT_CAPABILITY] = super::workflow_turns::descriptor();
        }
        if outcome_inputs {
            body["capability_manifest"][super::workflow_turns::OUTCOME_INPUT_CAPABILITY] = super::workflow_turns::descriptor();
        }
        if flag_reader {
            body["capability_manifest"][super::sdk_behavior_flags::READER_CAPABILITY] = super::workflow_turns::descriptor();
        }
        if let Some(registration) = super::workflow_turns::patch_registration(&raw).map_err(worker_refusal)? {
            body["capability_manifest"][super::workflow_turns::PATCH_CAPABILITY] = registration;
            patches = true;
        }
    }
    // PHP names an unnamed worker with a fresh ULID.
    if body["worker_id"].is_null() {
        body["worker_id"] = json!(ulid::Ulid::new().to_string());
    }
    // Missing type lists are empty; capabilities keep their non-empty
    // strings (`nonEmptyStringArray`).
    for field in ["supported_workflow_types", "supported_activity_types"] {
        if body[field].is_null() {
            body[field] = json!([]);
        }
    }
    let flags: Vec<Value> = body["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|flag| flag.as_str().is_some_and(|flag| !flag.is_empty()))
        .cloned()
        .collect();
    let grouped_condition_replay = flags.iter().any(|flag| flag == "grouped_condition_wait_replay");
    body["capabilities"] = json!(flags);
    let negotiate = protocol.trim() == "1.20"
        && body["capabilities"].as_array().is_some_and(|flags| flags.iter().any(|flag| flag == "task_delivery_offers"));
    // Server #1598: a strict registration is refused, writing nothing,
    // unless this server can serve that worker without binary Avro.
    let strict = super::avro_json_strict::requested(&body["capabilities"]);
    if strict
        && let Some(refusal) = super::avro_json_strict::registration_refusal(
            runtime.strict_phases(), runtime.auth.anonymous, &body, &raw["capability_manifest"],
        )
    {
        return Err(worker_refusal(refusal));
    }
    let confirmation = super::avro_json_strict::confirmation(runtime.strict_phases(), &body);
    let registered = runtime.register(body, Some(protocol)).await.map_err(worker_refusal)?;
    let mut response = worker_envelope(registered, capabilities());
    if strict {
        response["avro_json_strict"] = confirmation;
    }
    if negotiate && response["registration_token"].is_string()
        && let Some(descriptor) = runtime.task_delivery_descriptor()
    {
        response["server_capabilities"]["task_delivery"] = descriptor;
    }
    // Earlier SDKs recognize this server flag but cannot replay a physical
    // reopen. Publish it only to workers that implement the replay contract.
    if grouped_condition_replay {
        response["server_capabilities"]["grouped_condition_waits"] = json!({"supported":true,"version":1});
    }
    // server#1477: producers learn here whether to send a cause list.
    super::failure_causes::advertise(&runtime, &mut response["server_capabilities"]);
    let target_build = super::continuations::target_build_registration(&response["capability_manifest"]);
    if target_build {
        response["server_capabilities"][super::continuations::TARGET_BUILD_CAPABILITY] = json!(true);
    }
    let selected = if turns {
        response["server_capabilities"][super::workflow_turns::CAPABILITY] = super::workflow_turns::descriptor();
        if child_inputs {
            response["server_capabilities"][super::workflow_turns::CHILD_INPUT_CAPABILITY] = super::workflow_turns::descriptor();
        }
        if group_inputs {
            response["server_capabilities"][super::workflow_turns::GROUP_INPUT_CAPABILITY] = super::workflow_turns::descriptor();
        }
        if outcome_inputs {
            response["server_capabilities"][super::workflow_turns::OUTCOME_INPUT_CAPABILITY] = super::workflow_turns::descriptor();
        }
        if flag_reader {
            response["server_capabilities"][super::sdk_behavior_flags::READER_CAPABILITY] = super::workflow_turns::descriptor();
            // Server #1784: only an acknowledged reader may propose flags.
            if runtime.workflow_turn_mode().sdk_behavior_flag_authoring() {
                response["server_capabilities"][super::sdk_behavior_flags::AUTHORING_CAPABILITY] = super::workflow_turns::descriptor();
            }
        }
        if patches {
            response["server_capabilities"][super::workflow_turns::PATCH_CAPABILITY] = super::workflow_turns::descriptor();
        }
        Some(super::workflow_turns::PROTOCOL_VERSION)
    } else {
        target_build.then_some(super::continuations::TARGET_BUILD_PROTOCOL_VERSION)
    };
    if let Some(version) = selected {
        response["protocol_version"] = json!(version);
    }
    let mut response = (StatusCode::CREATED, Json(response)).into_response();
    if let Some(version) = selected {
        response.headers_mut().insert(
            "x-durable-workflow-protocol-version",
            HeaderValue::from_static(version),
        );
    }
    Ok(response)
}

/// `WorkerProtocol::json` names the protocol and server capabilities on
/// every worker response, refusals included.
fn worker_refusal(error: super::RuntimeError) -> super::RuntimeError {
    match error {
        super::RuntimeError::Protocol { status, response } => super::RuntimeError::Protocol {
            status,
            response: worker_response(response),
        },
        other => other,
    }
}

/// A workflow-task response, with every payload as Avro JSON when the
/// requester asked for it and holds its authority (Server #1598, W2), and
/// otherwise as it is. `answer` already has its worker envelope.
async fn workflow_task_response(
    runtime: &Runtime, headers: &HeaderMap, request: &Value, surface: super::avro_json_workflow_egress::Surface,
    status: StatusCode, answer: Value, page: Option<super::avro_json_workflow_egress::Page>,
) -> Response {
    use super::avro_json_workflow_egress::Surface;
    // Server #1598 (W3): a strict workflow worker is never sent binary. Its
    // polls decline and release in their own loops; here, a history page
    // asks to be retried, a completion drops a carried poll it cannot
    // project, and a continuation history answers ineligible.
    if matches!(surface, Surface::History | Surface::Completion | Surface::ContinuationHistory) {
        match strict_workflow_requester(runtime, request).await {
            Ok(false) => {}
            Ok(true) => return Box::pin(strict_answer(runtime, headers, request, surface, status, answer, page)).await,
            Err(error) => return worker_refusal(error).into_response(),
        }
    }
    let Some(requester) = runtime.workflow_projection_requester(request)
        .filter(|_| super::avro_json_workflow_egress::any_payload(&answer))
    else {
        return (status, Json(answer)).into_response();
    };
    let Ok(protocol) = request_protocol(headers) else {
        return (status, Json(answer)).into_response();
    };
    let original = answer.clone();
    let (answer, bounds) = projection_envelope(runtime, headers, answer);
    match runtime.project_workflow_response(requester, &answer, page, bounds, protocol,
        super::avro_json_workflow_egress::AUTHORITY_TIMEOUT).await
    {
        Ok(bytes) => (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(reason) => {
            runtime.workflow_response_fallbacks().record(surface, reason);
            (status, Json(original)).into_response()
        }
    }
}

/// The answer as it will be sent, and the bounds its projection is measured
/// against: every capabilities copy as the digest layer leaves it, less a
/// digest member that layer may add to each.
fn projection_envelope(runtime: &Runtime, headers: &HeaderMap, mut answer: Value) -> (Value, super::avro_json_workflow_egress::Bounds) {
    let current = runtime.advertised_projections().slot();
    if answer["protocol_version"].is_null() {
        answer["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
    }
    answer["server_capabilities"] = current.clone();
    let mut copies = 1;
    for carried in ["workflow_poll", "activity_poll"] {
        if let Some(carried) = answer.get_mut(carried).and_then(|poll| poll.get_mut("answer"))
            .filter(|carried| carried.get("server_capabilities").is_some())
        {
            carried["server_capabilities"] = current.clone();
            copies += 1;
        }
    }
    let growth = copies * super::capabilities_digest::response_growth_per_copy(headers);
    let bounds = super::avro_json_workflow_egress::Bounds::new(
        super::payload_limits::max_payload_bytes(), runtime.structural.payload_bytes, growth,
    );
    (answer, bounds)
}

/// Whether the request's worker (`worker_id`, else `lease_owner`) is a
/// strict registration that lists workflow types (Server #1598, W3).
async fn strict_workflow_requester(runtime: &Runtime, request: &Value) -> Result<bool> {
    let Some(worker) = request["worker_id"].as_str().or_else(|| request["lease_owner"].as_str()) else {
        return Ok(false);
    };
    Ok(runtime.strict_workflow_registration(worker).await?.is_some_and(|registration| registration.workflow))
}

/// A strict worker's answer with every payload as Avro JSON, or why
/// nothing can be sent. With the workflow phase off nothing is projected.
async fn strict_projection(
    runtime: &Runtime, headers: &HeaderMap, request: &Value, answer: &Value,
    page: Option<super::avro_json_workflow_egress::Page>,
) -> std::result::Result<Vec<u8>, super::avro_json_strict::Decline> {
    use super::avro_json_strict::Decline;
    if runtime.strict_workflow_limits().is_none() {
        return Err(Decline::Transient);
    }
    let requester = super::avro_json_workflow_egress::Requester::of(request).ok_or(Decline::Transient)?;
    let protocol = request_protocol(headers).map_err(|_| Decline::Transient)?;
    let (answer, bounds) = projection_envelope(runtime, headers, answer.clone());
    if !super::avro_json_workflow_egress::any_payload(&answer) {
        return serde_json::to_vec(&super::capabilities_digest::Spliced(&answer)).map_err(|_| Decline::Transient);
    }
    runtime.project_workflow_response(requester, &answer, page, bounds, protocol, super::avro_json_strict_workflow::CODEC_WAIT)
        .await.map_err(super::avro_json_strict_workflow::decline)
}

/// Returns a task leased in `answer` (a poll answer, or a carried poll's
/// answer) that a strict worker will not be sent. A lease that is no
/// longer this one returns when it expires.
async fn release_strict_task(runtime: &Runtime, answer: &Value, decline: super::avro_json_strict::Decline) {
    let task = &answer["task"];
    let owner = task["lease_owner"].as_str().unwrap_or_default();
    let _ = match task["task_kind"].as_str() {
        Some("update_validation") => match (task["update_validation_task_id"].as_str(), task["update_validation_attempt"].as_i64()) {
            (Some(id), Some(attempt)) => runtime.release_strict_validation(id, owner, attempt).await,
            _ => Ok(false),
        },
        Some("query") => match (task["query_task_id"].as_str(), task["query_task_attempt"].as_i64()) {
            (Some(id), Some(attempt)) => runtime.release_strict_query(id, owner, attempt).await,
            _ => Ok(false),
        },
        _ => match (task["task_id"].as_str(), task["workflow_task_attempt"].as_i64()) {
            (Some(id), Some(attempt)) => runtime.release_strict_workflow_task(id, owner, attempt, decline).await,
            _ => Ok(false),
        },
    };
}

/// A strict worker's leased poll answer as Avro JSON, or the decline after
/// its lease was returned. Nothing binary is sent.
async fn strict_delivery(
    runtime: &Runtime, headers: &HeaderMap, request: &Value, answer: Value,
) -> std::result::Result<Response, super::avro_json_strict::Decline> {
    let page = super::avro_json_workflow_egress::Page::first(&answer, &["task"]);
    match strict_projection(runtime, headers, request, &answer, page).await {
        Ok(bytes) => Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response()),
        Err(decline) => {
            runtime.strict_declines().record(decline);
            release_strict_task(runtime, &answer, decline).await;
            Err(decline)
        }
    }
}

/// A strict worker's history page, completion or continuation history.
async fn strict_answer(
    runtime: &Runtime, headers: &HeaderMap, request: &Value, surface: super::avro_json_workflow_egress::Surface,
    status: StatusCode, mut answer: Value, page: Option<super::avro_json_workflow_egress::Page>,
) -> Response {
    use super::avro_json_workflow_egress::Surface;
    let bytes = |bytes: Vec<u8>| (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response();
    let decline = match strict_projection(runtime, headers, request, &answer, page).await {
        Ok(projected) => return bytes(projected),
        Err(decline) => decline,
    };
    runtime.strict_declines().record(decline);
    match surface {
        Surface::Completion => {
            // The completion is committed. A carried poll this worker
            // cannot read is returned, and the answer is sent without it.
            if let Some(carried) = answer.get("workflow_poll").and_then(|poll| poll.get("answer"))
                .filter(|carried| carried["task"].is_object())
            {
                release_strict_task(runtime, carried, decline).await;
            }
            if let Some(fields) = answer.as_object_mut() {
                fields.remove("workflow_poll");
            }
            match strict_projection(runtime, headers, request, &answer, None).await {
                Ok(projected) => bytes(projected),
                Err(_) => worker_refusal(super::avro_json_strict_workflow::retry_later()).into_response(),
            }
        }
        Surface::ContinuationHistory => {
            // Nothing is written by this probe: the worker does not
            // speculate, and resumes through an ordinary workflow claim.
            let ineligible = json!({"task_id": answer["task_id"], "activity_attempt_id": answer["activity_attempt_id"],
                "continuation": {"version": 1, "eligible": false, "reason": "avro_json_projection"},
                "protocol_version": super::WORKER_PROTOCOL_VERSION,
                "server_capabilities": runtime.advertised_projections().slot()});
            (status, Json(ineligible)).into_response()
        }
        _ => worker_refusal(super::avro_json_strict_workflow::retry_later()).into_response(),
    }
}

/// The poll a strict registration's workflow-side poll is, if it is one,
/// after its admission: the workflow phase on and the registration's
/// active token presented. Checked before any claim.
async fn strict_poll_admission(runtime: &Runtime, body: &Value) -> Result<bool> {
    if !strict_workflow_requester(runtime, body).await? {
        return Ok(false);
    }
    let token = super::avro_json_egress::registration_token(body);
    let authority = match (token, body["worker_id"].as_str()) {
        (Some(token), Some(worker)) if runtime.strict_workflow_limits().is_some() =>
            Some(runtime.workflow_response_authority(worker, token).await?),
        _ => None,
    };
    super::avro_json_strict_workflow::admission(runtime.strict_workflow_limits().is_some(), token, authority)
        .map_err(worker_refusal)?;
    Ok(true)
}

/// Which workflow-side poll a strict loop repeats.
#[derive(Clone, Copy)]
enum StrictPoll<'a> {
    Workflow { registration: Option<&'a str> },
    UpdateValidation,
    Query,
}

/// A strict workflow-side poll: a leased task whose payloads all project
/// to Avro JSON, or nothing. A declined delivery is released and the poll
/// stays open, claiming again (skipping marked tasks), until a task is
/// delivered or the poll's own wait ends.
async fn strict_workflow_poll(
    runtime: &Runtime, headers: &HeaderMap, body: Value, protocol: &str, kind: StrictPoll<'_>, default_wait: u64,
) -> Result<Response> {
    let wait = match body.get("timeout_seconds") {
        None | Some(Value::Null) => default_wait,
        Some(value) => super::laravel_validation::integer(value).and_then(|t| u64::try_from(t).ok()).unwrap_or(0),
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait);
    let mut request = body.clone();
    loop {
        let answer = match kind {
            StrictPoll::Workflow { registration } => {
                let mut answer = Box::pin(runtime.poll_workflow_tasks(request.clone(), protocol, registration)).await.map_err(worker_refusal)?;
                if let Some(registration) = registration {
                    runtime.project_trace_origin(&mut answer, registration).await;
                }
                answer
            }
            StrictPoll::UpdateValidation => worker_response(Box::pin(runtime.poll_update_validation(request.clone(), protocol)).await.map_err(worker_refusal)?),
            StrictPoll::Query => Box::pin(runtime.poll_query(request.clone(), protocol)).await?,
        };
        if !answer["task"].is_object() {
            return Ok(Json(answer).into_response());
        }
        if let Ok(response) = Box::pin(strict_delivery(runtime, headers, &body, answer)).await {
            return Ok(response);
        }
        // A marked task is skipped by the next claim; any other decline
        // waits briefly first, so a busy codec is not retried in a loop.
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep(STRICT_TRANSIENT_BACKOFF.min(left)).await;
        // The claim waits in whole seconds: wait out the fraction first, so
        // the re-claim's own wait ends at this poll's deadline.
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let whole = remaining.as_secs();
        tokio::time::sleep(remaining - std::time::Duration::from_secs(whole)).await;
        request["timeout_seconds"] = json!(whole);
    }
}

/// Which surface a leased poll answer is, by its task's kind.
fn poll_surface(answer: &Value) -> super::avro_json_workflow_egress::Surface {
    use super::avro_json_workflow_egress::Surface;
    match answer["task"]["task_kind"].as_str() {
        Some("update_validation") => Surface::UpdateValidation,
        Some("query") => Surface::Query,
        _ => Surface::WorkflowPoll,
    }
}

pub(super) fn worker_response(body: Value) -> Value {
    worker_envelope(body, capabilities_slot())
}

/// `body` with the worker protocol version and these capabilities.
fn worker_envelope(mut body: Value, capabilities: Value) -> Value {
    body["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
    body["server_capabilities"] = capabilities;
    body
}
/// A worker session answer: PHP's status, its body repeating it, and the
/// worker protocol envelope.
fn session_answer(answer: super::worker_sessions::Answer) -> Response {
    (answer.status, Json(worker_response(answer.body))).into_response()
}

async fn create_worker_session(
    Extension(runtime): Extension<Runtime>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    let protocol = request_protocol(&headers)?;
    runtime.create_worker_session(body, protocol).await.map(session_answer).map_err(worker_refusal)
}

async fn heartbeat_worker_session(
    Extension(runtime): Extension<Runtime>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    let protocol = request_protocol(&headers)?;
    runtime.heartbeat_worker_session(&session_id, body, protocol).await.map(session_answer).map_err(worker_refusal)
}

/// The holder may name itself in the JSON body or as `?worker_id=`.
async fn close_worker_session(
    Extension(runtime): Extension<Runtime>,
    Path(session_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response> {
    let protocol = request_protocol(&headers)?;
    let mut fields = if body.is_empty() {
        json!({})
    } else {
        super::json_body::from_slice::<Value>(&body).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
    };
    if let Some(worker_id) = query.get("worker_id")
        && fields.get("worker_id").is_none()
    {
        fields["worker_id"] = json!(worker_id);
    }
    runtime.close_worker_session(&session_id, fields, protocol).await.map(session_answer).map_err(worker_refusal)
}

async fn list_worker_sessions(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    runtime.list_worker_sessions().await.map(Json)
}

async fn show_worker_session(Extension(runtime): Extension<Runtime>, Path(session_id): Path<String>) -> Result<Json<Value>> {
    runtime.show_worker_session(&session_id).await.map(Json)
}

async fn worker_heartbeat(
    Extension(runtime): Extension<Runtime>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    runtime.worker_heartbeat(body, Some(request_protocol(&headers)?)).await.map(Json)
}
fn metrics_config(runtime: &Runtime) -> super::operator_metrics::MetricsConfig {
    super::operator_metrics::MetricsConfig {
        // `MatchingRoleSnapshot` reports the configured task leases.
        workflow_task_lease_seconds: runtime.queries.workflow_task_lease_seconds,
        activity_task_lease_seconds: runtime.queries.activity_task_lease_seconds,
        abandoned_upload_expiry_seconds: runtime.external.abandoned_seconds.max(1),
        structural: runtime.structural,
    }
}

async fn operator_metrics(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    Ok(Json(
        runtime.operator_metrics(&metrics_config(&runtime)).await?,
    ))
}

async fn operator_dashboard(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    Ok(Json(runtime.operator_dashboard(&metrics_config(&runtime), false, None).await?))
}

async fn bounded_operator_dashboard(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    Ok(Json(runtime.operator_dashboard(&metrics_config(&runtime), true, None).await?))
}

/// `workflowTypeOperatorDashboard`: the bounded dashboard with its run
/// figures narrowed to the listed workflow types.
async fn workflow_type_operator_dashboard(
    Extension(runtime): Extension<Runtime>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    let types = super::operator_dashboard::workflow_types(query.get("workflow_types").map(String::as_str))?;
    Ok(Json(runtime.operator_dashboard(&metrics_config(&runtime), true, Some(&types)).await?))
}

type QueryMap = Query<std::collections::HashMap<String, String>>;

async fn repair_status(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    Ok(Json(runtime.repair_status().await?))
}

/// `SystemController::repairPass`: 207 when a candidate failed.
async fn repair_pass(Extension(runtime): Extension<Runtime>, body: axum::body::Bytes) -> Result<Response> {
    let request = super::repair_pass::pass_request(&request_json(&body)?)?;
    let report = runtime.repair_pass(&request).await?;
    let failed = super::repair_pass::failed(&report);
    Ok(pass_response((report, failed)))
}

async fn retention_status(Extension(runtime): Extension<Runtime>, Query(query): QueryMap) -> Result<Json<Value>> {
    let limit = super::retention::status_limit(query.get("limit").map(String::as_str))?;
    Ok(Json(runtime.retention_status(limit).await?))
}

/// PHP's passes answer 207 when any item failed.
fn pass_response((report, failed): (Value, bool)) -> Response {
    let status = if failed { StatusCode::MULTI_STATUS } else { StatusCode::OK };
    (status, Json(report)).into_response()
}

/// PHP reads an empty body as empty input and refuses malformed JSON.
fn request_json(body: &[u8]) -> Result<Value> {
    if body.trim_ascii().is_empty() {
        return Ok(Value::Null);
    }
    super::json_body::from_slice(body).map_err(|_| super::RuntimeError::Protocol {
        status: StatusCode::BAD_REQUEST,
        response: json!({"message": "Request bodies must contain valid JSON.", "reason": "malformed_json",
            "json_error": "Syntax error"}),
    })
}

async fn retention_pass(Extension(runtime): Extension<Runtime>, body: axum::body::Bytes) -> Result<Response> {
    let (limit, run_ids) = super::retention::pass_request(&request_json(&body)?, "run_ids")?;
    Ok(pass_response(runtime.retention_pass(limit, run_ids).await?))
}

async fn activity_timeout_pass(Extension(runtime): Extension<Runtime>, body: axum::body::Bytes) -> Result<Response> {
    let (limit, ids) = super::retention::pass_request(&request_json(&body)?, "execution_ids")?;
    Ok(pass_response(runtime.activity_timeout_pass(limit, ids).await?))
}

async fn activity_timeout_status(
    Extension(runtime): Extension<Runtime>,
    Query(query): QueryMap,
) -> Result<Json<Value>> {
    let limit = super::retention::status_limit(query.get("limit").map(String::as_str))?;
    Ok(Json(runtime.activity_timeout_status(limit).await?))
}

async fn system_metrics(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    Ok(Json(runtime.system_metrics().await?))
}

async fn prometheus_metrics(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    Ok(Json(runtime.prometheus_metrics().await?))
}

/// The Prometheus text exposition route (Server #534).
const METRICS_PATH: &str = "/metrics";

/// `GET /metrics`: the namespace's backlog, admission, retry, schedule, run
/// and activity series in Prometheus text format 0.0.4. A failed read is a
/// 503 with no samples, so a scraper records the target as down and an
/// autoscaler never reads missing telemetry as an empty queue.
async fn prometheus_exposition(
    Extension(runtime): Extension<Runtime>,
    Extension(AuthenticatedPrincipal { principal }): Extension<AuthenticatedPrincipal>,
    Extension(request_metrics): Extension<HttpRequestMetrics>,
) -> Response {
    match runtime.prometheus_exposition().await {
        Ok(mut text) => {
            // Process-wide aggregates appear on one conventional scrape. A
            // namespace-bound credential must never see other tenants' timing.
            if principal.tenant.is_none() && runtime.namespace() == "default" {
                request_metrics.append_exposition(&mut text);
                runtime.auth_guard.append_exposition(&mut text);
                // Server #1746 (slice 4): carrier deliveries, by carrier.
                runtime.invocable_carriers().append_exposition(&mut text);
                if runtime.strict_metrics_enabled() {
                    runtime.strict_declines().append_exposition(&mut text);
                }
                if runtime.avro_json_workflow_task_responses_enabled() {
                    runtime.workflow_response_fallbacks().append_exposition(&mut text);
                }
            }
            (
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8")),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
                text,
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8")),
                (header::RETRY_AFTER, HeaderValue::from_static("5")),
            ],
            "# Durable Workflow metrics are unavailable: a storage read failed.\n",
        )
            .into_response(),
    }
}

async fn payload_cleanup_status(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    Ok(Json(runtime.payload_cleanup_status(&metrics_config(&runtime)).await?))
}

/// PHP answers 207 when the pass blocked any reference, or while a committed
/// retention deletion is still pending.
async fn payload_cleanup_pass(Extension(runtime): Extension<Runtime>, body: axum::body::Bytes) -> Result<Response> {
    let limit = super::payload_cleanup::pass_limit(&request_json(&body)?)?;
    let report = runtime.payload_cleanup_pass(limit).await?;
    let blocked = report["blocked"].as_i64().is_some_and(|blocked| blocked > 0)
        || report["retention_cleanup"]["pending"].as_i64().is_some_and(|pending| pending > 0);
    Ok(pass_response((json!({"namespace": runtime.namespace(), "cleanup": report}), blocked)))
}

/// `external-payloads:backup-hold status`, scoped to `owner` when given.
async fn backup_hold_status(
    Extension(runtime): Extension<Runtime>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    let owner = super::backup_hold::status_owner(query.get("owner").map(String::as_str))?;
    Ok(Json(runtime.backup_hold_status(owner.as_deref()).await?))
}

async fn change_backup_hold(runtime: &Runtime, action: super::backup_hold::Action, body: &[u8]) -> Result<Json<Value>> {
    let request = super::backup_hold::request(&request_json(body)?, action)?;
    Ok(Json(runtime.change_backup_hold(action, &request).await?))
}

async fn acquire_backup_hold(Extension(runtime): Extension<Runtime>, body: axum::body::Bytes) -> Result<Json<Value>> {
    change_backup_hold(&runtime, super::backup_hold::Action::Acquire, &body).await
}

async fn renew_backup_hold(Extension(runtime): Extension<Runtime>, body: axum::body::Bytes) -> Result<Json<Value>> {
    change_backup_hold(&runtime, super::backup_hold::Action::Renew, &body).await
}

async fn release_backup_hold(Extension(runtime): Extension<Runtime>, body: axum::body::Bytes) -> Result<Json<Value>> {
    change_backup_hold(&runtime, super::backup_hold::Action::Release, &body).await
}

/// PHP answers 503 while a check reports an error.
async fn system_health(Extension(runtime): Extension<Runtime>) -> Result<Response> {
    let (unavailable, body) = runtime.system_health(&metrics_config(&runtime)).await?;
    let status = if unavailable {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    Ok((status, Json(body)).into_response())
}

/// `GET /api/workers`: one page of at most 100 registrations (Server #553).
/// `page_size` is 1 to 100, by default 100; `next_page_token` continues a
/// listing from the token the previous page returned.
async fn list_workers(
    Extension(runtime): Extension<Runtime>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    use super::worker_management::{WORKER_PAGE_SIZE, WorkerListFilter, page_after};
    let page_size = match query.get("page_size").map(|size| size.trim()).filter(|size| !size.is_empty()) {
        None => WORKER_PAGE_SIZE,
        Some(size) => size
            .parse::<i64>()
            .ok()
            .filter(|size| (1..=WORKER_PAGE_SIZE).contains(size))
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_page_size"))?,
    };
    let after = match query.get("next_page_token").filter(|token| !token.is_empty()) {
        None => None,
        Some(token) => Some(page_after(token).ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "invalid_page_token"))?),
    };
    runtime
        .list_workers(&WorkerListFilter {
            task_queue: query.get("task_queue").map(String::as_str),
            status: query.get("status").map(String::as_str),
            after: after.as_deref(),
            page_size,
        })
        .await
        .map(Json)
}
/// `GET /api/task-queues`: one page of at most
/// [`super::task_queues::TASK_QUEUE_PAGE_SIZE`] queues (Server #1691).
async fn list_task_queues(
    Extension(runtime): Extension<Runtime>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>> {
    let page = super::list_pages::Page::requested(&query, super::task_queues::TASK_QUEUE_PAGE_SIZE)?;
    runtime.list_task_queues(&page).await.map(Json)
}
/// `GET /api/task-queues/{name}`.
async fn describe_task_queue(
    Extension(runtime): Extension<Runtime>,
    Path(task_queue): Path<String>,
) -> Result<Json<Value>> {
    let mut answer = runtime.describe_task_queue(&task_queue).await?;
    // Server #1598: ready tasks no strict worker will be offered.
    let count = |marks: Vec<(String, Value)>, limits, reasons: &mut serde_json::Map<String, Value>| {
        let mut count = 0_u64;
        for (_, payload) in marks {
            if let Some(reason) = super::avro_json_strict::view(&payload, limits).and_then(|view| view["reason"].as_str().map(str::to_owned)) {
                count += 1;
                let entry = reasons.entry(reason).or_insert(json!(0));
                *entry = json!(entry.as_u64().unwrap_or(0) + 1);
            }
        }
        count
    };
    let mut reasons = serde_json::Map::new();
    let mut strict = serde_json::Map::new();
    if let Some(limits) = runtime.strict_limits() {
        let activities = count(runtime.strict_marks(None, Some(&task_queue)).await?, limits, &mut reasons);
        strict.insert("ineligible_ready_activity_tasks".into(), json!(activities));
    }
    if let Some(limits) = runtime.strict_workflow_limits() {
        let workflows = count(runtime.strict_workflow_marks(None, Some(&task_queue)).await?, limits, &mut reasons);
        strict.insert("ineligible_ready_workflow_tasks".into(), json!(workflows));
    }
    if !strict.is_empty() {
        strict.insert("reasons".into(), Value::Object(reasons));
        answer["avro_json_strict"] = Value::Object(strict);
    }
    Ok(Json(answer))
}
/// `GET /api/task-queues/{name}/build-ids`.
async fn task_queue_build_ids(
    Extension(runtime): Extension<Runtime>,
    Path(task_queue): Path<String>,
) -> Result<Json<Value>> {
    runtime.task_queue_build_ids(&task_queue).await.map(Json)
}
/// `POST /api/task-queues/{name}/build-ids/promote`.
async fn build_id_promote(
    Extension(runtime): Extension<Runtime>,
    Path(task_queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    build_id_action(runtime, task_queue, body, super::deployments::Action::Promote).await
}
/// `POST /api/task-queues/{name}/build-ids/drain`.
async fn build_id_drain(
    Extension(runtime): Extension<Runtime>,
    Path(task_queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    build_id_action(runtime, task_queue, body, super::deployments::Action::Drain).await
}
/// `POST /api/task-queues/{name}/build-ids/resume`.
async fn build_id_resume(
    Extension(runtime): Extension<Runtime>,
    Path(task_queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    build_id_action(runtime, task_queue, body, super::deployments::Action::Resume).await
}
async fn build_id_action(
    runtime: Runtime,
    task_queue: String,
    body: Value,
    action: super::deployments::Action,
) -> Result<(StatusCode, Json<Value>)> {
    let (status, body) = runtime.build_id_action(&task_queue, body, action).await?;
    Ok((status, Json(body)))
}
/// `GET /api/task-queues/{name}/retirement` (Server #519): every live
/// dependency on the queue, read-only.
async fn task_queue_retirement(
    Extension(runtime): Extension<Runtime>,
    Path(task_queue): Path<String>,
) -> Result<Json<Value>> {
    runtime.retirement(&task_queue, super::retirement::Target::Queue).await.map(Json)
}
/// `POST /api/task-queues/{name}/retire` (Server #519): retire every cohort
/// on the queue, refused while any live dependency remains.
async fn task_queue_retire(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_queue): Path<String>,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    let retired_by = super::command_context::server_principal(request.principal());
    let (status, body) = runtime.retire(&task_queue, super::retirement::Target::Queue, request_json(&body)?, retired_by).await?;
    Ok((status, Json(body)))
}
/// `GET /api/task-queues/{name}/activity-dispatch` (Server #577).
async fn activity_dispatch(
    Extension(runtime): Extension<Runtime>,
    Path(task_queue): Path<String>,
) -> Result<Json<Value>> {
    runtime.activity_dispatch(&task_queue).await.map(Json)
}
/// `POST /api/task-queues/{name}/activity-dispatch/pause`: the pause records
/// the authenticated principal, never one the request names, and an optional
/// `reason`.
async fn pause_activity_dispatch(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    let paused_by = super::command_context::server_principal(request.principal());
    runtime.pause_activity_dispatch(&task_queue, &body, paused_by).await.map(Json)
}
/// `POST /api/task-queues/{name}/activity-dispatch/resume`, recording the
/// authenticated principal. The request has no fields.
async fn resume_activity_dispatch(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_queue): Path<String>,
) -> Result<Json<Value>> {
    let resumed_by = super::command_context::server_principal(request.principal());
    runtime.resume_activity_dispatch(&task_queue, resumed_by).await.map(Json)
}

fn staged_patch_actor(request: &CommandRequest) -> Result<Value> {
    let principal = request.principal();
    if principal.method != "none"
        && let Some(actor) = super::command_context::server_principal(principal)
    {
        return Ok(actor);
    }
    Err(refuse(StatusCode::FORBIDDEN, "staged_workflow_patch_requires_operator_identity"))
}

async fn list_staged_workflow_patches(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_queue): Path<String>,
) -> Result<Json<Value>> {
    staged_patch_actor(&request)?;
    runtime.list_staged_workflow_patches(&task_queue).await.map(Json)
}

async fn stage_workflow_patch(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    change_staged_patch(&runtime, &request, &task_queue, &body, super::staged_patch_rollouts::Operation::Stage).await
}

async fn activate_workflow_patch(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_queue): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    change_staged_patch(&runtime, &request, &task_queue, &body, super::staged_patch_rollouts::Operation::Activate).await
}

async fn change_staged_patch(
    runtime: &Runtime, request: &CommandRequest, task_queue: &str, body: &Value,
    operation: super::staged_patch_rollouts::Operation,
) -> Result<Json<Value>> {
    let actor = staged_patch_actor(request)?;
    let change_id = body["change_id"].as_str()
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_staged_workflow_patch_change_id"))?;
    runtime.update_staged_workflow_patch(task_queue, change_id, operation, actor).await.map(Json)
}
/// `GET /api/task-queues/{name}/priority-fairness`.
async fn priority_fairness(
    Extension(runtime): Extension<Runtime>,
    Path(task_queue): Path<String>,
) -> Result<Json<Value>> {
    runtime.priority_fairness(&task_queue).await.map(Json)
}
/// `GET /api/deployments`.
async fn list_deployments(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    runtime.deployments().await.map(Json)
}
/// `GET /api/deployments/{name}`: the name holds slashes,
/// `namespace/task_queue@build_id`.
async fn show_deployment(
    Extension(runtime): Extension<Runtime>,
    Path(name): Path<String>,
) -> Result<(StatusCode, Json<Value>)> {
    // Server #519: `{name}/retirement` previews the guarded retirement.
    if let Some(name) = name.strip_suffix("/retirement") {
        return Ok((StatusCode::OK, Json(runtime.deployment_retirement(name).await?)));
    }
    let (status, body) = runtime.deployment(&name).await?;
    Ok((status, Json(body)))
}
/// `POST /api/deployments/{name}/{promote|drain|resume|rollback|retire}`.
async fn deployment_action(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(name): Path<String>,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Response {
    // Server #519: the guarded retirement, with an optional JSON body.
    if let Some(name) = name.strip_suffix("/retire") {
        let retired_by = super::command_context::server_principal(request.principal());
        let result = match request_json(&body) {
            Ok(body) => runtime.deployment_retire(name, body, retired_by).await,
            Err(error) => Err(error),
        };
        return match result {
            Ok((status, body)) => (status, Json(body)).into_response(),
            Err(error) => error.into_response(),
        };
    }
    let Some((name, action)) = name
        .rsplit_once('/')
        .and_then(|(name, action)| super::deployments::Action::named(action).map(|action| (name, action)))
    else {
        return route_fallback(axum::http::Method::POST, uri).await;
    };
    match runtime.deployment_action(name, action).await {
        Ok((status, body)) => (status, Json(body)).into_response(),
        Err(error) => error.into_response(),
    }
}
async fn describe_worker(
    Extension(runtime): Extension<Runtime>,
    Path(worker_id): Path<String>,
) -> Result<Json<Value>> {
    runtime.describe_worker(&worker_id).await.map(Json)
}
async fn deregister(
    Extension(runtime): Extension<Runtime>,
    Path(worker_id): Path<String>,
) -> Result<Json<Value>> {
    runtime.deregister(&worker_id).await.map(Json)
}
async fn remove_worker(
    Extension(runtime): Extension<Runtime>,
    Path(worker_id): Path<String>,
) -> Result<Json<Value>> {
    runtime.remove_worker(&worker_id).await.map(Json)
}
async fn deregister_fenced(
    Extension(runtime): Extension<Runtime>,
    Path(worker_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response> {
    match runtime.deregister_fenced(&worker_id, body.clone()).await {
        Ok(receipt) => Ok(Json(worker_response(receipt)).into_response()),
        Err(error) => {
            if let super::RuntimeError::Protocol { status, response } = error {
                return Err(super::RuntimeError::Protocol {
                    status,
                    response: worker_response(response),
                });
            }
            let Some(reason) = super::worker_incarnations::transient_reason(&error) else {
                return Err(error);
            };
            let mut response = (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(worker_response(json!({
                    "reason":reason,"operation":"deregister_worker","worker_id":worker_id,
                    "registration_token":body["registration_token"],"outcome":"unknown",
                    "retryable":true,"retry_after_seconds":1
                }))),
            )
                .into_response();
            response
                .headers_mut()
                .insert("retry-after", HeaderValue::from_static("1"));
            Ok(response)
        }
    }
}
/// `WorkerController::pollWorkflowTasks`' request rules.
pub(super) const WORKFLOW_POLL_RULES: &super::laravel_rules::Rules = &[
    ("worker_id", &[Rule::Required, Rule::String]),
    ("task_queue", &[Rule::Required, Rule::String]),
    ("build_id", &[Rule::Nullable, Rule::String]),
    ("poll_request_id", &[Rule::Nullable, Rule::String, Rule::Max(255)]),
    ("timeout_seconds", &[Rule::Nullable, Rule::Integer, Rule::Min(0), Rule::Max(60)]),
    ("history_page_size", &[Rule::Nullable, Rule::Integer, Rule::Min(1), Rule::Max(1000)]),
    ("accept_history_encoding", &[Rule::Nullable, Rule::String, Rule::Max(64)]),
    ("task_kinds", &[Rule::Nullable, Rule::Array, Rule::Min(1), Rule::Max(2)]),
    ("task_kinds.*", &[Rule::String, Rule::Distinct, Rule::In(&["workflow", "update_validation"])]),
];

/// `ActivityTaskController::poll`'s request rules.
pub(super) const ACTIVITY_POLL_RULES: &super::laravel_rules::Rules = &[
    ("worker_id", &[Rule::Required, Rule::String]),
    ("task_queue", &[Rule::Required, Rule::String]),
    ("build_id", &[Rule::Nullable, Rule::String]),
    ("poll_request_id", &[Rule::Nullable, Rule::String, Rule::Max(255)]),
    ("timeout_seconds", &[Rule::Nullable, Rule::Integer, Rule::Min(0), Rule::Max(60)]),
];

/// A poll's request rules, answered as PHP's worker plane answers a
/// validation failure: in the worker envelope.
fn poll_rules(body: &Value, rules: &super::laravel_rules::Rules) -> Result<()> {
    super::laravel_rules::validate(&super::laravel_rules::normalize(body), rules).map_err(worker_refusal)
}

#[derive(Clone)]
struct ExactTaskOfferRefusal;

async fn worker_offer(runtime: Runtime, headers: HeaderMap, body: Value, kind: &'static str) -> Result<Response> {
    use super::task_offer_dispatch as delivery;
    let protocol = request_protocol(&headers)?.trim();
    if runtime.auth.anonymous {
        return Err(refuse(StatusCode::UNAUTHORIZED, "task_offer_authentication_required"));
    }
    if protocol != "1.20"
        || headers.get(delivery::DELIVERY_HEADER).and_then(|value| value.to_str().ok()) != Some(delivery::DELIVERY_PROTOCOL)
        || headers.get_all(delivery::DELIVERY_HEADER).iter().count() != 1
    {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "unsupported_task_delivery_protocol"));
    }
    poll_rules(&body, if kind == "workflow" { WORKFLOW_POLL_RULES } else { ACTIVITY_POLL_RULES })?;
    let (status, answer) = runtime.handle_task_offer(kind, &body, protocol).await?;
    // Each definitive answer is decided under the transition lock after the
    // logical poll's receipt was read. The worker releases only the selected
    // packet (or, for authority loss, the old incarnation), so the body is
    // exactly `task`, `poll_status` and `reason`, without the worker envelope.
    let definitive = status == StatusCode::CONFLICT && matches!(answer["reason"].as_str(),
        Some("task_offer_expired" | "task_offer_unclaimable" | "task_offer_lease_ended"
            | "task_offer_conflict" | "worker_registration_lost_authority"));
    if definitive {
        let mut response = (status, Json(answer)).into_response();
        response.extensions_mut().insert(ExactTaskOfferRefusal);
        return Ok(response);
    }
    if kind == "activity" || !answer["task"].is_object() {
        return Ok((status, Json(answer)).into_response());
    }
    let page = super::avro_json_workflow_egress::Page::first(&answer, &["task"]);
    let surface = match kind {
        "query" => super::avro_json_workflow_egress::Surface::Query,
        "update_validation" => super::avro_json_workflow_egress::Surface::UpdateValidation,
        _ => poll_surface(&answer),
    };
    Ok(workflow_task_response(&runtime, &headers, &body, surface, status, answer, page).await)
}

macro_rules! task_offer_endpoint {
    ($handler:ident, $kind:literal) => {
        async fn $handler(Extension(runtime): Extension<Runtime>, headers: HeaderMap, Json(body): Json<Value>) -> Result<Response> {
            worker_offer(runtime, headers, body, $kind).await
        }
    };
}

task_offer_endpoint!(offer_workflow, "workflow");
task_offer_endpoint!(offer_activity, "activity");
task_offer_endpoint!(offer_query, "query");
task_offer_endpoint!(offer_validation, "update_validation");

fn require_legacy_poll(headers: &HeaderMap, body: &Value) -> Result<()> {
    if headers.contains_key(super::task_offer_dispatch::DELIVERY_HEADER) || body.get("task_offer_token").is_some() {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "task_offer_endpoint_required"));
    }
    Ok(())
}

async fn poll_workflow(
    Extension(runtime): Extension<Runtime>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    require_legacy_poll(&headers, &body)?;
    let protocol = request_protocol(&headers)?;
    poll_rules(&body, WORKFLOW_POLL_RULES)?;
    let registration = if runtime.observability_context_enabled() {
        super::observability_context::poll_registration(&headers, &body).map(str::to_owned)
    } else {
        None
    };
    // Server #1598 (W3): a strict registration is sent Avro JSON or nothing.
    if Box::pin(strict_poll_admission(&runtime, &body)).await? {
        let wait = runtime.worker_poll_wait();
        return Box::pin(strict_workflow_poll(&runtime, &headers, body, protocol,
            StrictPoll::Workflow { registration: registration.as_deref() }, wait)).await;
    }
    let request = body.clone();
    let mut answer = runtime.poll_workflow_tasks(body, protocol, registration.as_deref()).await.map_err(worker_refusal)?;
    if let Some(registration) = registration {
        runtime.project_trace_origin(&mut answer, &registration).await;
    }
    let page = super::avro_json_workflow_egress::Page::first(&answer, &["task"]);
    let surface = poll_surface(&answer);
    Ok(workflow_task_response(&runtime, &headers, &request, surface, StatusCode::OK, answer, page).await)
}

async fn poll_update_validation(
    Extension(runtime): Extension<Runtime>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    require_legacy_poll(&headers, &body)?;
    let protocol = request_protocol(&headers)?;
    if Box::pin(strict_poll_admission(&runtime, &body)).await? {
        let wait = runtime.worker_poll_wait();
        return Box::pin(strict_workflow_poll(&runtime, &headers, body, protocol, StrictPoll::UpdateValidation, wait)).await;
    }
    let request = body.clone();
    let answer = runtime.poll_update_validation(body, protocol).await.map_err(worker_refusal)?;
    Ok(workflow_task_response(&runtime, &headers, &request, super::avro_json_workflow_egress::Surface::UpdateValidation,
        StatusCode::OK, worker_response(answer), None).await)
}

async fn approve_update_validation(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    request_protocol(&headers)?;
    let (status, body) = runtime.complete_update_validation(&task_id, body, false).await.map_err(worker_refusal)?;
    Ok((status, Json(worker_response(body))))
}

async fn reject_update_validation(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    request_protocol(&headers)?;
    let (status, body) = runtime.complete_update_validation(&task_id, body, true).await.map_err(worker_refusal)?;
    Ok((status, Json(worker_response(body))))
}
async fn poll_activity(
    Extension(runtime): Extension<Runtime>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    require_legacy_poll(&headers, &body)?;
    let protocol = request_protocol(&headers)?;
    poll_rules(&body, ACTIVITY_POLL_RULES)?;
    let trace = runtime.observability_context_enabled()
        .then(|| super::observability_context::poll_registration(&headers, &body)).flatten();
    let avro = runtime.activity_poll_avro_json_token(&body);
    let projection = super::avro_json_egress::Projection { avro: avro.is_some(), trace: trace.is_some() };
    let registration = trace.or(avro).map(str::to_owned);
    let wait = runtime.worker_poll_wait();
    let trace_registration = registration.as_deref().filter(|_| projection.trace);
    let strict = runtime.strict_limits();
    // Server #1598: a strict registration's poll is answered with Avro JSON
    // arguments or nothing. The registration is read before the poll.
    let strict_poller = match (strict, body["worker_id"].as_str()) {
        (Some(_), Some(worker_id)) => runtime.strict_registration(worker_id).await?,
        _ => false,
    };
    let grants = super::avro_json_strict::PollGrants { trace_registration, strict };
    let strict_poll = strict.filter(|_| strict_poller).map(|limits| {
        // The poll's own wait, as the store reads it; an invalid value is
        // refused by the poll itself.
        let wait = match body.get("timeout_seconds") {
            None | Some(Value::Null) => wait,
            Some(value) => super::laravel_validation::integer(value).and_then(|t| u64::try_from(t).ok()).unwrap_or(0),
        };
        (limits, body.clone(), tokio::time::Instant::now() + std::time::Duration::from_secs(wait))
    });
    let mut answer = runtime.poll_with_trace_registration(body, "activity", protocol, Default::default(), wait, grants).await?;
    if let Some((limits, body, deadline)) = strict_poll
        && answer["task"].is_object()
    {
        return strict_activity_poll(&runtime, &headers, body, answer, protocol, grants, deadline, projection.trace, limits).await;
    }
    let Some(token) = registration else {
        return Ok(Json(answer).into_response());
    };

    // Include the final worker metadata in the uncompressed response budget.
    // Only capability-digest decoration can increase the projected body later.
    if projection.avro {
        if answer["protocol_version"].is_null() {
            answer["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
        }
        answer["server_capabilities"] = runtime.advertised_projections().slot();
    }
    let answer = std::sync::Arc::new(answer);
    let growth = super::capabilities_digest::activity_poll_response_growth(&headers);
    if let Some(bytes) = runtime.project_activity_poll(&answer, &token, projection, growth).await {
        return Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response());
    }
    Ok(Json(answer.as_ref()).into_response())
}

/// A strict worker's leased task with Avro JSON arguments, or the decline
/// after the delivery is returned to its queue (Server #1598). Nothing
/// binary is ever sent.
async fn strict_activity_delivery(
    runtime: &Runtime, headers: &HeaderMap, mut answer: Value, token: Option<&str>,
    poll_request_id: Option<&str>, trace: bool, limits: super::avro_json_strict::Limits,
) -> std::result::Result<Response, super::avro_json_strict::Decline> {
    use super::avro_json_strict::{Decline, mark};
    if answer["protocol_version"].is_null() {
        answer["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
    }
    answer["server_capabilities"] = runtime.advertised_projections().slot();
    let answer = std::sync::Arc::new(answer);
    let growth = super::capabilities_digest::activity_poll_response_growth(headers);
    let decline = match token {
        Some(token) => match runtime.project_strict_activity_poll(&answer, token, trace, growth).await {
            Ok(bytes) => return Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response()),
            Err(decline) => decline,
        },
        None => Decline::Transient,
    };
    runtime.strict_declines().record(decline);
    let mark = match decline {
        Decline::Deterministic(reason) => Some(mark(reason, limits)),
        Decline::Transient => None,
    };
    if let Some(token) = token {
        // A delivery that cannot be returned now (for example after the
        // registration was replaced) returns when its provisional lease
        // expires. Either way the worker is sent nothing.
        let _ = runtime.decline_strict_activity_delivery(&answer["task"], token, poll_request_id, mark).await;
    }
    Err(decline)
}

/// How long a transient strict decline waits before polling again, so a
/// busy codec is not retried in a tight loop.
const STRICT_TRANSIENT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);

/// A strict poll whose first claim was declined keeps the poll open, as any
/// long poll does, until a task this worker can take is delivered or the
/// poll's own wait ends. Marked tasks are skipped by the claim, so a queue
/// holding only marked tasks waits out the poll instead of answering at once.
#[allow(clippy::too_many_arguments)]
async fn strict_activity_poll(
    runtime: &Runtime, headers: &HeaderMap, body: Value, mut answer: Value, protocol: &str,
    grants: super::avro_json_strict::PollGrants<'_>, deadline: tokio::time::Instant, trace: bool,
    limits: super::avro_json_strict::Limits,
) -> Result<Response> {
    use super::avro_json_strict::Decline;
    let token = super::avro_json_egress::registration_token(&body).map(str::to_owned);
    let poll_request_id = body["poll_request_id"].as_str().map(str::to_owned);
    loop {
        if answer["task"].is_object() {
            let decline = match strict_activity_delivery(
                runtime, headers, answer, token.as_deref(), poll_request_id.as_deref(), trace, limits,
            ).await {
                Ok(response) => return Ok(response),
                Err(decline) => decline,
            };
            if decline == Decline::Transient {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                tokio::time::sleep(STRICT_TRANSIENT_BACKOFF.min(left)).await;
            }
            answer = Value::Null;
        }
        // The claim waits in whole seconds: wait out the fraction first, so
        // the re-claim's own wait ends at this poll's deadline.
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let whole = remaining.as_secs();
        tokio::time::sleep(remaining - std::time::Duration::from_secs(whole)).await;
        if whole == 0 {
            let mut empty = super::store::activity_server_time("activity",
                json!({"task": null, "poll_status": "empty", "server_capabilities": capabilities_slot()}));
            empty["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
            return Ok(Json(empty).into_response());
        }
        let mut again = body.clone();
        again["timeout_seconds"] = json!(whole);
        answer = runtime.poll_with_trace_registration(again, "activity", protocol, Default::default(), 0, grants).await?;
        if !answer["task"].is_object() {
            return Ok(Json(answer).into_response());
        }
    }
}

fn request_protocol(headers: &HeaderMap) -> Result<&str> {
    headers
        .get("x-durable-workflow-protocol-version")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "missing_protocol_version"))
}
async fn admit_activity_delivery(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    runtime.admit_activity_delivery(&task_id, body).await
        .map(|body| Json(worker_response(body)))
        .map_err(worker_refusal)
}

async fn release_activity_delivery(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    runtime.release_activity_delivery(&task_id, body).await
        .map(|body| Json(worker_response(body)))
        .map_err(worker_refusal)
}

async fn heartbeat_task(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    runtime.heartbeat_task(&task_id, body).await.map(|body| Json(worker_response(body)))
}

async fn deliver_cancellation(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    runtime
        .deliver_cancellation(&task_id, body, request_protocol(&headers)?)
        .await
        // `WorkerProtocol::json`: every answer carries the worker envelope,
        // the bridge's refused deliveries included.
        .map(|body| Json(worker_response(body)))
        .map_err(worker_refusal)
}
async fn complete_workflow(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    WorkflowWorkerBody(mut body, _, _): WorkflowWorkerBody<WorkflowTaskComplete>,
) -> Result<Response> {
    // A carried request uses the standalone poll's normalization. Do not
    // recursively normalize its identity as part of the authored completion.
    let activity_poll = body.as_object_mut().and_then(|fields| fields.remove("activity_poll"));
    let workflow_poll = body.as_object_mut().and_then(|fields| fields.remove("workflow_poll"));
    let mut body = completion_checks(&task_id, &headers, body)?;
    if let Some(poll) = activity_poll { body["activity_poll"] = poll; }
    if let Some(poll) = workflow_poll { body["workflow_poll"] = poll; }
    let attempt = body["workflow_task_attempt"].clone();
    let requester = requester_of(&body);
    let answer = runtime
        .complete_workflow(&task_id, body, Some(request.principal().clone()), headers.get("x-durable-workflow-protocol-version").and_then(|value| value.to_str().ok()))
        .await
        .map_err(|error| {
            completion_refusal(
                error,
                &task_id,
                "workflow_task_attempt",
                attempt,
                "Workflow task not found.",
            )
        })?;
    Ok(completion_response(&runtime, &headers, &requester, worker_response(answer)).await)
}

/// The fields of a completion request a projection reads: the presented
/// registration token and the lease owner.
fn requester_of(body: &Value) -> Value {
    json!({"lease_owner": body["lease_owner"], "registration_token": body["registration_token"]})
}

/// A completion's answer: a carried workflow poll's page can be shortened,
/// and a continuation tail is projected with it.
async fn completion_response(runtime: &Runtime, headers: &HeaderMap, requester: &Value, answer: Value) -> Response {
    let page = super::avro_json_workflow_egress::Page::first(&answer, &["workflow_poll", "answer", "task"]);
    workflow_task_response(runtime, headers, requester, super::avro_json_workflow_egress::Surface::Completion,
        StatusCode::OK, answer, page).await
}

/// The completion request's checks before the runtime, shared by the
/// completion and the cancellation scope checkpoint.
fn completion_checks(task_id: &str, headers: &HeaderMap, body: Value) -> Result<Value> {
    // PHP validates the message-stream fields first, then its transport
    // rules, before every guard, ownership included.
    super::message_streams::check_completion_fields(&body).map_err(worker_refusal)?;
    let body = super::completion_rules::checked(body, Some(request_protocol(headers)?)).map_err(worker_refusal)?;
    if body["commands"].as_array().is_some_and(|commands| {
        commands
            .iter()
            .any(|command| command["type"] == "upsert_memo")
    }) {
        memo_protocol(headers)?;
    }
    // `guardTypedSearchAttributeCommandsAvailable`.
    if body["commands"].as_array().is_some_and(|commands| {
        commands.iter().any(|command| {
            command["type"] == "upsert_search_attributes" && command.get("attribute_types").is_some()
        })
    }) && !protocol_at_least(headers, 16)?
    {
        let minimum = super::search_attribute_upserts::MINIMUM_PROTOCOL_VERSION;
        return Err(super::RuntimeError::Protocol {
            status: StatusCode::CONFLICT,
            response: json!({"task_id":task_id,"workflow_task_attempt":body["workflow_task_attempt"],
                "outcome":"rejected","recorded":false,"reason":"typed_search_attributes_unavailable",
                "requested_version":request_protocol(headers)?,"minimum_protocol_version":minimum,
                "remediation":format!("Complete typed search-attribute updates only through server nodes advertising worker protocol {minimum} or newer.")}),
        });
    }
    if !super::message_streams::Completion::of(&body).is_empty() && !protocol_at_least(headers, 15)? {
        let minimum = super::message_streams::MINIMUM_PROTOCOL_VERSION;
        return Err(super::RuntimeError::Protocol {
            status: StatusCode::CONFLICT,
            response: json!({"task_id":task_id,"workflow_task_attempt":body["workflow_task_attempt"],
                "outcome":"rejected","reason":"message_streams_unavailable",
                "requested_version":request_protocol(headers)?,"minimum_protocol_version":minimum,
                "remediation":format!("Send the X-Durable-Workflow-Protocol-Version header with worker protocol {minimum} or newer.")}),
        });
    }
    Ok(body)
}

/// POST …/cancellation-scopes/checkpoint (`checkpointCancellationScopePrefix`):
/// protocol 1.20, the checkpoint fields, then a completion's checks and
/// guards, with Core's checkpoint in place of the completion. Every answer
/// is in the worker envelope; Core's answers carry the history refresh
/// token, at 200, 404 for an unknown task, or 409.
async fn checkpoint_cancellation_scope(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    WorkflowWorkerBody(body, _, _): WorkflowWorkerBody<ScopeCheckpoint>,
) -> Result<(StatusCode, Json<Value>)> {
    let protocol = request_protocol(&headers)?;
    if !super::cancellation_scopes::protocol_supported(protocol) {
        return Ok((StatusCode::CONFLICT, Json(worker_response(json!({"checkpointed": false,
            "reason": "cancellation_scope_checkpoint_requires_protocol_1_20"})))));
    }
    let normalized = super::laravel_rules::normalize(&body);
    super::laravel_rules::validate(&normalized, super::scope_checkpoint::RULES).map_err(worker_refusal)?;
    let checkpoint = super::scope_checkpoint::Checkpoint::of(&normalized, super::scope_checkpoint::Kind::Scope);
    let body = completion_checks(&task_id, &headers, body)?;
    let attempt = body["workflow_task_attempt"].clone();
    let mut response = runtime
        .checkpoint_cancellation_scope(&task_id, body, Some(request.principal().clone()), Some(protocol), &checkpoint)
        .await
        .map_err(|error| completion_refusal(error, &task_id, "workflow_task_attempt", attempt, "Workflow task not found."))?;
    let status = super::scope_checkpoint::status(&response);
    // Server's claim check answers before Core, without the token.
    if response["reason"] != "active_claim_cancellation_not_supported"
        && response.get("history_refresh_page_token").is_none()
    {
        response["history_refresh_page_token"] = json!("MA==");
    }
    Ok((status, Json(worker_response(response))))
}

/// Whether the request's worker protocol is `1.<minor>` or newer.
fn protocol_at_least(headers: &HeaderMap, minor: u32) -> Result<bool> {
    Ok(request_protocol(headers)?
        .strip_prefix("1.")
        .and_then(|value| value.parse::<u32>().ok())
        .is_some_and(|value| value >= minor))
}

fn memo_protocol(headers: &HeaderMap) -> Result<()> {
    let version = request_protocol(headers)?;
    if version
        .strip_prefix("1.")
        .and_then(|minor| minor.parse::<u32>().ok())
        .is_none_or(|minor| minor < 14)
    {
        return Err(super::RuntimeError::Protocol {
            status: StatusCode::CONFLICT,
            response: json!({"reason":"workflow_metadata_capability_protocol_mismatch",
                "worker_capability":"memo_upserts","minimum_protocol_version":"1.14","recorded":false}),
        });
    }
    Ok(())
}
async fn fail_workflow_task(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    if body.get(super::sdk_behavior_flags::INCOMPATIBILITY).is_some() {
        if request_protocol(&headers)? != super::workflow_turns::PROTOCOL_VERSION {
            return Err(worker_refusal(refuse(StatusCode::CONFLICT, "sdk_behavior_flags_reader_not_negotiated")));
        }
        return runtime.release_unsupported_sdk_behavior_flag(&task_id, body).await
            .map(|body| Json(worker_response(body))).map_err(worker_refusal);
    }
    if body["failure"]["reason"] == super::workflow_turns::UNSUPPORTED_PATCH {
        if request_protocol(&headers)? != super::workflow_turns::PROTOCOL_VERSION {
            return Err(worker_refusal(refuse(StatusCode::CONFLICT, "staged_workflow_patches_not_negotiated")));
        }
        return runtime.release_unsupported_workflow_patch(&task_id, body).await
            .map(|body| Json(worker_response(body))).map_err(worker_refusal);
    }
    if body["failure"]["reason"] == super::continuations::PROMOTED_BUILD_UNAVAILABLE
        && !super::continuations::target_build_protocol(Some(request_protocol(&headers)?))
    {
        return Err(worker_refusal(super::continuations::refuse_target("unsupported_target_build", false)));
    }
    let attempt = body["workflow_task_attempt"].clone();
    runtime
        .fail_workflow_task(&task_id, body)
        .await
        .map_err(|error| {
            completion_refusal(
                error,
                &task_id,
                "workflow_task_attempt",
                attempt,
                "Workflow task not found.",
            )
        })
        .map(|body| Json(worker_response(body)))
}

async fn complete_activity(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    ActivityWorkerBody(body, _, _): ActivityWorkerBody<ActivityComplete>,
) -> Result<Response> {
    let attempt = body["activity_attempt_id"].clone();
    let requester = requester_of(&body);
    let answer = runtime
        .complete_activity(&task_id, body, request_protocol(&headers)?)
        .await
        .map_err(|error| {
            completion_refusal(
                error,
                &task_id,
                "activity_attempt_id",
                attempt,
                "Activity task not found.",
            )
        })?;
    Ok(completion_response(&runtime, &headers, &requester, worker_response(answer)).await)
}

/// POST …/continuation/history (Server #1078): the run's history for a
/// worker deciding whether to compute its next workflow task ahead of time.
async fn continuation_history(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    let attempt = body["activity_attempt_id"].clone();
    let requester = requester_of(&body);
    let answer = runtime
        .continuation_history(&task_id, body)
        .await
        .map_err(|error| completion_refusal(error, &task_id, "activity_attempt_id", attempt, "Activity task not found."))?;
    Ok(workflow_task_response(&runtime, &headers, &requester, super::avro_json_workflow_egress::Surface::ContinuationHistory,
        StatusCode::OK, worker_response(answer), None).await)
}

/// POST …/continuation/complete (Server #1078): the activity result,
/// resumed task, commands and exact-request receipt share one commit.
async fn complete_activity_continuation(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    WorkflowWorkerBody(body, _, _): WorkflowWorkerBody<ContinuationComplete>,
) -> Result<Response> {
    let protocol = request_protocol(&headers)?;
    let requester = requester_of(&body);
    // Server #1181: version 2 has its own request member and transaction.
    if super::continuation_v2::requested(&body) {
        let continuation = super::continuation_v2::parse(body.get("continuation")).map_err(worker_refusal)?;
        if !body["workflow_poll"].is_object() {
            return Err(worker_refusal(super::refuse(StatusCode::UNPROCESSABLE_ENTITY, "continuation_requires_workflow_poll")));
        }
        let owner = super::text(&body, "lease_owner").map_err(worker_refusal)?.to_owned();
        completion_checks(&task_id, &headers, json!({"lease_owner": owner, "workflow_task_attempt": 1,
            "commands": continuation.commands, "sticky_cache": continuation.sticky_cache}))?;
        let attempt = body["activity_attempt_id"].clone();
        let answer = runtime.complete_activity_continuation_v2(&task_id, body, continuation,
            Some(request.principal().clone()), protocol).await
            .map_err(|error| continuation_refusal(error, &task_id, attempt))?;
        return Ok(completion_response(&runtime, &headers, &requester, worker_response(answer)).await);
    }
    let continuation = super::continuation::parse(body.get("continuation").cloned()).map_err(worker_refusal)?;
    if !body["workflow_poll"].is_object() {
        return Err(worker_refusal(super::refuse(StatusCode::UNPROCESSABLE_ENTITY, "continuation_requires_workflow_poll")));
    }
    let owner = super::text(&body, "lease_owner").map_err(worker_refusal)?.to_owned();
    completion_checks(&task_id, &headers, json!({"lease_owner": owner,
        "workflow_task_attempt": 1, "commands": continuation.commands}))?;
    let attempt = body["activity_attempt_id"].clone();
    let answer = runtime.complete_activity_continuation(&task_id, body, continuation,
        Some(request.principal().clone()), protocol).await
        .map_err(|error| continuation_refusal(error, &task_id, attempt))?;
    Ok(completion_response(&runtime, &headers, &requester, worker_response(answer)).await)
}

/// A continuation's refusal, in the activity completion's shape.
fn continuation_refusal(error: super::RuntimeError, task_id: &str, attempt: Value) -> super::RuntimeError {
    let error = completion_refusal(error, task_id, "activity_attempt_id", attempt.clone(), "Activity task not found.");
    match error {
        super::RuntimeError::Protocol { status, mut response } => {
            // A refused nested workflow task never committed. Report
            // the caller's original activity authority, not a rolled-
            // back task identity that the worker could mistake for a lease.
            if let Some(fields) = response.as_object_mut() {
                fields.insert("task_id".into(), json!(task_id));
                fields.insert("activity_attempt_id".into(), attempt);
                fields.insert("recorded".into(), json!(false));
                fields.remove("workflow_task_attempt");
            }
            super::RuntimeError::Protocol { status, response }
        }
        other => other,
    }
}

fn completion_refusal(
    error: super::RuntimeError,
    task_id: &str,
    attempt_field: &str,
    attempt: Value,
    message: &str,
) -> super::RuntimeError {
    match error {
        // The bridge's refusal of a batch it cannot apply, in PHP's
        // completion shape.
        super::RuntimeError::Refused { status, reason: "invalid_commands" } if status == StatusCode::CONFLICT => {
            let mut response = json!({"task_id":task_id,"outcome":"completed","recorded":false,"run_id":null,
                "run_status":null,"created_task_ids":[],"reason":"invalid_commands"});
            response[attempt_field] = attempt;
            super::RuntimeError::Protocol { status, response: worker_response(response) }
        }
        super::RuntimeError::Refused { status, reason } if status == StatusCode::CONFLICT => {
            let mut response = json!({"reason":reason,"message":reason,"task_id":task_id});
            response[attempt_field] = attempt;
            super::RuntimeError::Protocol { status, response }
        }
        super::RuntimeError::Refused {
            status,
            reason: "task_not_found",
        } if status == StatusCode::NOT_FOUND => {
            let mut response = json!({"task_id":task_id,"error":message,"reason":"task_not_found",
                "protocol_version":super::WORKER_PROTOCOL_VERSION,"server_capabilities":capabilities_slot()});
            response[attempt_field] = attempt;
            super::RuntimeError::Protocol { status, response }
        }
        other => other,
    }
}

async fn heartbeat_activity(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    ActivityWorkerBody(body, _, _): ActivityWorkerBody<ActivityHeartbeat>,
) -> Result<Json<Value>> {
    // The worker-plane middleware already requires the header; keep the
    // handler's own refusal so the error order is unchanged.
    request_protocol(&headers)?;
    let attempt = body["activity_attempt_id"].clone();
    runtime
        .heartbeat_activity(&task_id, body)
        .await
        .map_err(|error| activity_not_found(error, &task_id, attempt))
        .map(Json)
}

/// `guardAttemptOwnership`'s answer for a task the namespace does not hold,
/// in the worker envelope, as the fail and heartbeat routes give it.
fn activity_not_found(error: super::RuntimeError, task_id: &str, attempt: Value) -> super::RuntimeError {
    match error {
        super::RuntimeError::Refused { status, reason: "task_not_found" } if status == StatusCode::NOT_FOUND => {
            super::RuntimeError::Protocol { status, response: worker_response(json!({"task_id":task_id,
                "activity_attempt_id":attempt,"error":"Activity task not found.","reason":"task_not_found"})) }
        }
        other => other,
    }
}

async fn renew_activity_lease(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    runtime.renew_activity_lease(&task_id, body).await.map(Json)
}

/// POST …/cancellation-scopes/open, prepare and deliver: each answer is
/// the route's own body and status, in the worker envelope.
async fn open_cancellation_scope(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    let (status, body) = runtime.open_cancellation_scope(&task_id, body, request_protocol(&headers)?).await?;
    Ok((status, Json(body)))
}

async fn prepare_cancellation_scope(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    let (status, body) = runtime.prepare_cancellation_scope(&task_id, body, request_protocol(&headers)?).await?;
    Ok((status, Json(body)))
}

async fn deliver_cancellation_scope(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    let (status, body) = runtime.deliver_cancellation_scope(&task_id, body, request_protocol(&headers)?).await?;
    Ok((status, Json(body)))
}

/// POST …/local-activities/checkpoint (`checkpointLocalActivityPrefix`,
/// Server #1827): protocol 1.20, then the scope checkpoint's path, with the
/// local reasons and receipt and a claim issued to a prepared-local worker.
/// Avro JSON payload members are not admitted here
/// ([`super::avro_json_ingress::WorkflowWorkerRoute`] never widens).
async fn checkpoint_local_activities(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    let body = request_json(&body)?;
    let protocol = request_protocol(&headers)?;
    if let Some((status, response)) = super::prepared_local::protocol_refusal(&body, Some(protocol)) {
        return Ok((status, Json(response)));
    }
    let normalized = super::laravel_rules::normalize(&body);
    super::laravel_rules::validate(&normalized, super::scope_checkpoint::RULES).map_err(worker_refusal)?;
    let checkpoint = super::scope_checkpoint::Checkpoint::of(&normalized, super::scope_checkpoint::Kind::Local);
    let body = completion_checks(&task_id, &headers, body)?;
    let attempt = body["workflow_task_attempt"].clone();
    let mut response = runtime
        .checkpoint_cancellation_scope(&task_id, body, Some(request.principal().clone()), Some(protocol), &checkpoint)
        .await
        .map_err(|error| completion_refusal(error, &task_id, "workflow_task_attempt", attempt, "Workflow task not found."))?;
    let status = super::scope_checkpoint::status(&response);
    if response.get("history_refresh_page_token").is_none() {
        response["history_refresh_page_token"] = json!("MA==");
    }
    Ok((status, Json(worker_response(response))))
}

/// POST …/local-activities/prepare (Server #1827).
async fn prepare_local_activity(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    let (status, body) = runtime.prepare_local_activity(&task_id, request_json(&body)?, request_protocol(&headers)?).await?;
    Ok((status, Json(body)))
}

/// POST …/local-activities/recover (Server #1827).
async fn recover_local_activity(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    let (status, body) = runtime.recover_local_activity(&task_id, request_json(&body)?, request_protocol(&headers)?).await?;
    Ok((status, Json(body)))
}

async fn local_activity_operation(
    runtime: Runtime,
    task_id: String,
    attempt_id: String,
    headers: HeaderMap,
    body: axum::body::Bytes,
    operation: super::prepared_local_attempts::Operation,
) -> Result<(StatusCode, Json<Value>)> {
    let (status, body) = runtime
        .local_activity_operation(&task_id, &attempt_id, operation, request_json(&body)?, request_protocol(&headers)?)
        .await?;
    Ok((status, Json(body)))
}

/// POST …/local-activities/{attempt}/control.
async fn control_local_activity(
    Extension(runtime): Extension<Runtime>,
    Path((task_id, attempt_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    local_activity_operation(runtime, task_id, attempt_id, headers, body, super::prepared_local_attempts::Operation::Control).await
}

/// POST …/local-activities/{attempt}/heartbeat.
async fn heartbeat_local_activity(
    Extension(runtime): Extension<Runtime>,
    Path((task_id, attempt_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    local_activity_operation(runtime, task_id, attempt_id, headers, body, super::prepared_local_attempts::Operation::Heartbeat).await
}

/// POST …/local-activities/{attempt}/outcome.
async fn outcome_local_activity(
    Extension(runtime): Extension<Runtime>,
    Path((task_id, attempt_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    local_activity_operation(runtime, task_id, attempt_id, headers, body, super::prepared_local_attempts::Operation::Outcome).await
}

/// POST …/local-activities/{attempt}/acknowledge-cancellation.
async fn acknowledge_local_activity_cancellation(
    Extension(runtime): Extension<Runtime>,
    Path((task_id, attempt_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    local_activity_operation(runtime, task_id, attempt_id, headers, body, super::prepared_local_attempts::Operation::Acknowledge).await
}

/// POST …/local-activities/checkpoint-group (`checkpointLocalActivityGroup`,
/// Server #1827): a group's prepared local members are admitted together in
/// one retained-claim checkpoint, with the commands authored before them.
/// The completion rules check each member as its `schedule_activity` shadow
/// (`parsePreparedLocalGroupCommands`); the members themselves are admitted
/// as local executions that start when the worker prepares them.
async fn checkpoint_local_group(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>)> {
    let mut body = request_json(&body)?;
    let protocol = request_protocol(&headers)?;
    if let Some((status, response)) = super::prepared_local::protocol_refusal(&body, Some(protocol)) {
        return Ok((status, Json(response)));
    }
    let normalized = super::laravel_rules::normalize(&body);
    super::laravel_rules::validate(&normalized, super::scope_checkpoint::RULES).map_err(worker_refusal)?;
    let mut checkpoint = super::scope_checkpoint::Checkpoint::of(&normalized, super::scope_checkpoint::Kind::Group);
    let mut invalid = false;
    if let Some(commands) = body.get_mut("commands").and_then(Value::as_array_mut) {
        for (index, command) in commands.iter_mut().enumerate() {
            if command["type"] != "prepare_local_activity" {
                continue;
            }
            match super::prepared_local_attempts::group_member_shadow(command) {
                Some(shadow) => {
                    checkpoint.members.insert(index, std::mem::replace(command, shadow));
                }
                None => invalid = true,
            }
        }
    }
    if invalid || checkpoint.members.is_empty() {
        let refused = json!({"checkpointed": false, "duplicate": false, "task_id": task_id,
            "reason": "invalid_local_activity_checkpoint_commands", "history_refresh_page_token": "MA=="});
        return Ok((StatusCode::CONFLICT, Json(worker_response(refused))));
    }
    let body = completion_checks(&task_id, &headers, body)?;
    let attempt = body["workflow_task_attempt"].clone();
    let mut response = runtime
        .checkpoint_cancellation_scope(&task_id, body, Some(request.principal().clone()), Some(protocol), &checkpoint)
        .await
        .map_err(|error| completion_refusal(error, &task_id, "workflow_task_attempt", attempt, "Workflow task not found."))?;
    let status = super::scope_checkpoint::status(&response);
    if response.get("history_refresh_page_token").is_none() {
        response["history_refresh_page_token"] = json!("MA==");
    }
    Ok((status, Json(worker_response(response))))
}

async fn acknowledge_activity_cancellation(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    runtime
        .acknowledge_activity_cancellation(&task_id, body, request_protocol(&headers)?)
        .await
        .map(Json)
}

async fn activity_status(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    runtime
        .activity_status(&task_id, body, request_protocol(&headers)?)
        .await
        .map(Json)
}
async fn fail_activity(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    ActivityWorkerBody(body, raw, _): ActivityWorkerBody<ActivityFail>,
) -> Result<Json<Value>> {
    let attempt = body["activity_attempt_id"].clone();
    runtime
        .fail_activity(&task_id, body, &raw)
        .await
        .map_err(|error| activity_not_found(error, &task_id, attempt))
        .map(|body| Json(worker_response(body)))
}
/// The query's command context, as PHP's controller builds it.
fn query_context(request: &CommandRequest, body: &Value, workflow_id: &str, name: &str) -> Value {
    let context = request.context(body, workflow_id, "query", metadata(&[("query_name", Some(json!(name)))]));
    json!({"source":"control_plane","context":context})
}

async fn query_current(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    let command = query_context(&request, &body, &workflow_id, &name);
    let (status, mut body) = runtime
        .query_workflow(&workflow_id, None, &name, body, Some(command))
        .await
        .map_err(|error| super::control_plane::Operation::Query(&name).refusal(error, &workflow_id, None))?;
    super::previews::answer_result(runtime.signal_codec.clone(), &mut body).await;
    Ok((status, Json(super::control_plane::Operation::Query(&name).response(body))))
}
async fn query_run(
    Extension(runtime): Extension<Runtime>,
    request: CommandRequest,
    Path((workflow_id, run_id, name)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    let command = query_context(&request, &body, &workflow_id, &name);
    let (status, mut body) = runtime
        .query_workflow(&workflow_id, Some(&run_id), &name, body, Some(command))
        .await
        .map_err(|error| {
            super::control_plane::Operation::Query(&name).refusal(error, &workflow_id, Some(&run_id))
        })?;
    super::previews::answer_result(runtime.signal_codec.clone(), &mut body).await;
    Ok((status, Json(super::control_plane::Operation::Query(&name).response(body))))
}
async fn poll_query(
    Extension(runtime): Extension<Runtime>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    require_legacy_poll(&headers, &body)?;
    if Box::pin(strict_poll_admission(&runtime, &body)).await? {
        let wait = runtime.query_poll_wait();
        return Box::pin(strict_workflow_poll(&runtime, &headers, body, request_protocol(&headers)?, StrictPoll::Query, wait)).await;
    }
    let request = body.clone();
    let answer = runtime.poll_query(body, request_protocol(&headers)?).await?;
    Ok(workflow_task_response(&runtime, &headers, &request, super::avro_json_workflow_egress::Surface::Query,
        StatusCode::OK, answer, None).await)
}
async fn complete_query(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    WorkflowWorkerBody(body, _, _): WorkflowWorkerBody<QueryComplete>,
) -> Result<Json<Value>> {
    runtime.complete_query(&task_id, body).await.map(Json)
}
#[derive(Deserialize)]
struct QueryStatusRequest {
    lease_owner: String,
    query_task_attempt: i64,
}
async fn query_status(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    request: Request,
) -> Result<Json<Value>> {
    let minor = request
        .headers()
        .get("x-durable-workflow-protocol-version")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .and_then(|version| version.split_once('.'))
        .and_then(|(_, minor)| minor.parse::<u8>().ok());
    if minor.is_none_or(|minor| minor < 20) {
        return Err(super::RuntimeError::Protocol {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            response: json!({"reason":"query_task_status_unavailable","error":"Query task observation requires worker protocol 1.20.","minimum_protocol_version":"1.20"}),
        });
    }
    let Query(claim) = Query::<QueryStatusRequest>::try_from_uri(request.uri())
        .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_query_status"))?;
    if claim.lease_owner.is_empty() || claim.query_task_attempt < 1 {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_query_status",
        ));
    }
    runtime
        .query_status(&task_id, &claim.lease_owner, claim.query_task_attempt)
        .await
        .map(Json)
}
async fn fail_query(
    Extension(runtime): Extension<Runtime>,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>> {
    if body["failure"]["reason"] == super::workflow_turns::UNSUPPORTED_PATCH {
        return runtime.release_unsupported_query_patch(&task_id, body).await.map(Json);
    }
    runtime.finish_query(&task_id, body, true).await.map(Json)
}
/// `GET /api/service-catalog/{catalog}`: endpoints, services, operations or calls.
async fn service_catalog_list(
    Extension(runtime): Extension<Runtime>,
    Path(catalog): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
) -> Response {
    match super::service_catalog::Catalog::from_path(&catalog) {
        Some(catalog) => runtime.service_catalog_list(&query, catalog).await.map(Json).into_response(),
        None => unavailable().await,
    }
}

/// `GET /api/service-catalog/{catalog}/{id}`.
async fn service_catalog_show(
    Extension(runtime): Extension<Runtime>,
    Path((catalog, id)): Path<(String, String)>,
    Query(query): Query<Vec<(String, String)>>,
) -> Response {
    match super::service_catalog::Catalog::from_path(&catalog) {
        Some(catalog) => runtime.service_catalog_show(&query, catalog, &id).await.map(Json).into_response(),
        None => unavailable().await,
    }
}

/// PHP's admin-only catalog routes: an endpoint, its services, a service's
/// operations, and each of those by name. Service-call reads, execution and
/// cancellation lie deeper and are operator routes.
fn catalog_admin_route(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/service-endpoints") else {
        return false;
    };
    let Some(rest) = rest.strip_prefix('/') else {
        return rest.is_empty();
    };
    let segments: Vec<&str> = rest.split('/').collect();
    segments.iter().all(|segment| !segment.is_empty())
        && matches!(
            segments.as_slice(),
            [_] | [_, "services"] | [_, "services", _] | [_, "services", _, "operations"] | [_, "services", _, "operations", _]
        )
}

/// PHP's operator routes for an operation's calls: execute, and a call's
/// show and cancel.
fn catalog_call_route(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/service-endpoints/") else {
        return false;
    };
    let segments: Vec<&str> = rest.split('/').collect();
    segments.iter().all(|segment| !segment.is_empty())
        && matches!(
            segments.as_slice(),
            [_, "services", _, "operations", _, "execute"]
                | [_, "services", _, "operations", _, "service-calls", _]
                | [_, "services", _, "operations", _, "service-calls", _, "cancel"]
        )
}

type CatalogQuery = Query<Vec<(String, String)>>;
type Created = Result<(StatusCode, Json<Value>)>;

/// The input a catalog write validates: `$request->all()`.
fn catalog_input(body: &[u8], query: &[(String, String)], level: super::service_endpoints::Level, create: bool) -> Result<Value> {
    let rules = super::service_endpoints::rules_for(level, create);
    Ok(super::service_endpoints::input(request_json(body)?, query, &rules))
}

/// `GET /api/service-endpoints`.
async fn service_endpoints_index(Extension(runtime): Extension<Runtime>) -> Result<Json<Value>> {
    runtime.list_service_endpoints().await.map(Json)
}

/// `POST /api/service-endpoints`.
async fn service_endpoint_store(Extension(runtime): Extension<Runtime>, Query(query): CatalogQuery, body: axum::body::Bytes) -> Created {
    let input = catalog_input(&body, &query, super::service_endpoints::Level::Endpoint, true)?;
    Ok((StatusCode::CREATED, Json(runtime.create_service_endpoint(input).await?)))
}

async fn service_endpoint_show(Extension(runtime): Extension<Runtime>, Path(endpoint): Path<String>) -> Result<Json<Value>> {
    runtime.show_service_endpoint(&endpoint).await.map(Json)
}

async fn service_endpoint_update(
    Extension(runtime): Extension<Runtime>,
    Path(endpoint): Path<String>,
    Query(query): CatalogQuery,
    body: axum::body::Bytes,
) -> Result<Json<Value>> {
    let input = catalog_input(&body, &query, super::service_endpoints::Level::Endpoint, false)?;
    runtime.update_service_endpoint(&endpoint, input).await.map(Json)
}

async fn service_endpoint_destroy(Extension(runtime): Extension<Runtime>, Path(endpoint): Path<String>) -> Result<Json<Value>> {
    runtime.delete_service_endpoint(&endpoint).await.map(Json)
}

async fn services_index(Extension(runtime): Extension<Runtime>, Path(endpoint): Path<String>) -> Result<Json<Value>> {
    runtime.list_services(&endpoint).await.map(Json)
}

async fn service_store(
    Extension(runtime): Extension<Runtime>,
    Path(endpoint): Path<String>,
    Query(query): CatalogQuery,
    body: axum::body::Bytes,
) -> Created {
    let input = catalog_input(&body, &query, super::service_endpoints::Level::Service, true)?;
    Ok((StatusCode::CREATED, Json(runtime.create_service(&endpoint, input).await?)))
}

async fn service_show(Extension(runtime): Extension<Runtime>, Path((endpoint, service)): Path<(String, String)>) -> Result<Json<Value>> {
    runtime.show_service(&endpoint, &service).await.map(Json)
}

async fn service_update(
    Extension(runtime): Extension<Runtime>,
    Path((endpoint, service)): Path<(String, String)>,
    Query(query): CatalogQuery,
    body: axum::body::Bytes,
) -> Result<Json<Value>> {
    let input = catalog_input(&body, &query, super::service_endpoints::Level::Service, false)?;
    runtime.update_service(&endpoint, &service, input).await.map(Json)
}

async fn service_destroy(Extension(runtime): Extension<Runtime>, Path((endpoint, service)): Path<(String, String)>) -> Result<Json<Value>> {
    runtime.delete_service(&endpoint, &service).await.map(Json)
}

async fn operations_index(Extension(runtime): Extension<Runtime>, Path((endpoint, service)): Path<(String, String)>) -> Result<Json<Value>> {
    runtime.list_operations(&endpoint, &service).await.map(Json)
}

async fn operation_store(
    Extension(runtime): Extension<Runtime>,
    Path((endpoint, service)): Path<(String, String)>,
    Query(query): CatalogQuery,
    body: axum::body::Bytes,
) -> Created {
    let input = catalog_input(&body, &query, super::service_endpoints::Level::Operation, true)?;
    Ok((StatusCode::CREATED, Json(runtime.create_operation(&endpoint, &service, input).await?)))
}

async fn operation_show(
    Extension(runtime): Extension<Runtime>,
    Path((endpoint, service, operation)): Path<(String, String, String)>,
) -> Result<Json<Value>> {
    runtime.show_operation([&endpoint, &service, &operation]).await.map(Json)
}

async fn operation_update(
    Extension(runtime): Extension<Runtime>,
    Path((endpoint, service, operation)): Path<(String, String, String)>,
    Query(query): CatalogQuery,
    body: axum::body::Bytes,
) -> Result<Json<Value>> {
    let input = catalog_input(&body, &query, super::service_endpoints::Level::Operation, false)?;
    runtime.update_operation([&endpoint, &service, &operation], input).await.map(Json)
}

async fn operation_destroy(
    Extension(runtime): Extension<Runtime>,
    Path((endpoint, service, operation)): Path<(String, String, String)>,
) -> Result<Json<Value>> {
    runtime.delete_operation([&endpoint, &service, &operation]).await.map(Json)
}

/// `POST .../operations/{operation}/execute`.
async fn operation_execute(
    Extension(runtime): Extension<Runtime>,
    Extension(authenticated): Extension<AuthenticatedPrincipal>,
    Path((endpoint, service, operation)): Path<(String, String, String)>,
    Query(query): CatalogQuery,
    body: axum::body::Bytes,
) -> Created {
    let caller = super::service_calls::Caller::from_principal(&authenticated.principal);
    let (status, body) = runtime
        .execute_service_operation([&endpoint, &service, &operation], request_json(&body)?, &query, caller)
        .await?;
    Ok((status, Json(body)))
}

/// `GET .../operations/{operation}/service-calls/{call}`.
async fn service_call_show(
    Extension(runtime): Extension<Runtime>,
    Path((endpoint, service, operation, call)): Path<(String, String, String, String)>,
) -> Result<Json<Value>> {
    runtime.show_service_call([&endpoint, &service, &operation], &call).await.map(Json)
}

/// `POST .../service-calls/{call}/cancel`.
async fn service_call_cancel(
    Extension(runtime): Extension<Runtime>,
    Path((endpoint, service, operation, call)): Path<(String, String, String, String)>,
    Query(query): CatalogQuery,
    body: axum::body::Bytes,
) -> Created {
    let (status, body) = runtime
        .cancel_service_operation_call([&endpoint, &service, &operation], &call, request_json(&body)?, &query)
        .await?;
    Ok((status, Json(body)))
}

/// A request no native route serves gets PHP's answer for it: 501 when PHP
/// serves it and native does not yet, else PHP's 405 or 404.
async fn route_fallback(method: axum::http::Method, uri: axum::http::Uri) -> Response {
    let path = uri.path();
    let (status, body) = match super::route_fallback::answer(method.as_str(), path) {
        super::route_fallback::Answer::NotImplemented => return unavailable().await,
        super::route_fallback::Answer::MethodNotAllowed(message) => {
            (StatusCode::METHOD_NOT_ALLOWED, json!({"message":message,"reason":"method_not_allowed"}))
        }
        super::route_fallback::Answer::NotFound(message) => (StatusCode::NOT_FOUND, json!({"message":message,"reason":"not_found"})),
    };
    // PHP's worker plane adds its protocol fields to every answer.
    let body = if path.starts_with("/api/worker/") { worker_response(body) } else { body };
    (status, Json(body)).into_response()
}
async fn unavailable() -> Response {
    refuse(
        StatusCode::NOT_IMPLEMENTED,
        "rust_capability_not_implemented",
    )
    .into_response()
}

#[cfg(test)]
mod worker_envelope_tests {
    use super::*;

    /// The completed body as the digest layer sends it, its slot written.
    fn complete(text: &str) -> Option<String> {
        complete_worker_envelope(text.as_bytes())
            .map(|bytes| super::super::capabilities_digest::write_all_slots(&String::from_utf8(bytes).unwrap()))
    }

    #[test]
    fn missing_members_are_appended_and_present_ones_untouched() {
        let completed = complete(r#"{"task":null,"poll_status":"empty"}"#).unwrap();
        let body: Value = serde_json::from_str(&completed).unwrap();
        assert_eq!(body["protocol_version"], super::super::WORKER_PROTOCOL_VERSION);
        assert_eq!(body["server_capabilities"], capabilities());
        // The original members keep their exact bytes and order.
        assert!(completed.starts_with(r#"{"task":null,"poll_status":"empty","protocol_version":"#));
        // A handler's own server_capabilities is kept; only the version is added.
        let completed = complete(r#"{"task":null,"server_capabilities":{"own":true}}"#).unwrap();
        let body: Value = serde_json::from_str(&completed).unwrap();
        assert_eq!(body["server_capabilities"], json!({"own": true}));
        assert_eq!(body["protocol_version"], super::super::WORKER_PROTOCOL_VERSION);
        // A handler's own protocol_version is never replaced.
        let completed = complete(r#"{"protocol_version":"1.7","x":1}"#).unwrap();
        let body: Value = serde_json::from_str(&completed).unwrap();
        assert_eq!(body["protocol_version"], "1.7");
    }

    #[test]
    fn complete_bodies_and_non_objects_are_left_alone() {
        assert_eq!(complete(r#"{"protocol_version":"1.20","server_capabilities":{}}"#), None);
        for body in [r#"[1,2]"#, r#""text""#, "42", "null", "{not json", ""] {
            assert_eq!(complete(body), None, "{body}");
        }
    }

    #[test]
    fn numbers_and_whitespace_keep_their_bytes() {
        // Re-serializing would turn these into 1.1 and a rounded float.
        let completed = complete("{\"a\":1.10,\"big\":123456789012345678901234567890} \n").unwrap();
        assert!(completed.starts_with("{\"a\":1.10,\"big\":123456789012345678901234567890,\"protocol_version\":"));
        assert!(completed.ends_with("} \n"));
        let completed = complete("{}").unwrap();
        assert!(completed.starts_with("{\"protocol_version\":"));
        serde_json::from_str::<Value>(&completed).unwrap();
    }

    #[test]
    fn explicit_null_members_are_set_where_they_stand() {
        // PHP's `??=` assigns to a null member and keeps its position.
        let completed = complete(r#"{"a":1.10,"protocol_version":null,"b":"x"}"#).unwrap();
        assert!(completed.starts_with(r#"{"a":1.10,"protocol_version":"1.20","b":"x","server_capabilities":{"#), "{completed}");
        let body: Value = serde_json::from_str(&completed).unwrap();
        assert_eq!(body["server_capabilities"], capabilities());
        let completed = complete(r#"{"server_capabilities":null,"protocol_version":"1.7"}"#).unwrap();
        let body: Value = serde_json::from_str(&completed).unwrap();
        assert_eq!(body["server_capabilities"], capabilities());
        assert_eq!(body["protocol_version"], "1.7");
        // Raw values, including big numbers, keep their bytes on this path too.
        let completed = complete(r#"{ "big" : 123456789012345678901234567890, "protocol_version" : null }"#).unwrap();
        assert!(completed.starts_with(r#"{"big":123456789012345678901234567890,"protocol_version":"1.20","#), "{completed}");
        // A non-null value, even a falsy one, is never replaced.
        for value in [r#""""#, "false", "0", "{}", "[]"] {
            let body = format!(r#"{{"protocol_version":{value},"server_capabilities":{value}}}"#);
            assert_eq!(complete(&body), None, "{body}");
        }
        // The last of duplicate names decides, as in PHP's decoded array.
        assert_eq!(complete(r#"{"protocol_version":null,"protocol_version":"1.7","server_capabilities":{}}"#), None);
        let completed = complete(r#"{"protocol_version":"1.7","protocol_version":null,"server_capabilities":{}}"#).unwrap();
        assert!(!completed.contains("1.7"), "{completed}");
    }

    #[test]
    fn bodies_that_are_not_utf8_pass_through() {
        assert_eq!(complete_worker_envelope(b"{\"a\":\"\xff\"}"), None);
        assert_eq!(complete_worker_envelope(b"{\"\xc3\x28\":1}"), None);
    }
}

#[cfg(test)]
mod named_namespace_route_tests {
    use super::*;

    #[test]
    fn named_namespaces_serve_provisional_delivery_and_continuations() {
        for path in [
            "/api/worker/activity-tasks/t-1/admit",
            "/api/worker/activity-tasks/t-1/release",
            "/api/worker/activity-tasks/t-1/continuation/history",
            "/api/worker/activity-tasks/t-1/continuation/complete",
            "/api/worker/activity-tasks/t-1/renew-lease",
        ] {
            assert!(named_namespace_operation("POST", path), "{path}");
        }
        assert!(!named_namespace_operation("POST", "/api/worker/activity-tasks/t-1/continuation/other"));
    }

    /// Every worker route a worker in the default namespace can call is
    /// also served in a named namespace; a new route that misses the
    /// allowlist would otherwise answer route-not-found there.
    #[test]
    fn every_inventoried_worker_route_is_served_in_named_namespaces() {
        let inventory: Value = serde_json::from_str(include_str!("route-authorization.v1.json")).unwrap();
        let mut checked = 0;
        for route in inventory["routes"].as_array().unwrap() {
            let path = route["path"].as_str().unwrap();
            if !path.starts_with("/api/worker/") {
                continue;
            }
            let concrete: String = path
                .split('/')
                .map(|segment| if segment.starts_with('{') { "id-1" } else { segment })
                .collect::<Vec<_>>()
                .join("/");
            let method = route["method"].as_str().unwrap();
            assert!(named_namespace_operation(method, &concrete), "{method} {path}");
            checked += 1;
        }
        assert!(checked >= 47, "only {checked} worker routes inventoried");
        assert!(!named_namespace_operation("POST", "/api/worker/activity-tasks/t-1/admit/extra"));
    }
}


#[cfg(test)]
mod export_download_tests {
    use super::export_disposition;

    #[test]
    fn export_downloads_name_the_run_and_keep_the_exact_name() {
        assert_eq!(
            export_disposition("order-42", "01RUN"),
            "attachment; filename=\"order-42-01RUN-history.json\"; filename*=UTF-8''order-42-01RUN-history.json"
        );
        assert_eq!(
            export_disposition("café \"x\"/;", "r"),
            "attachment; filename=\"caf___x___-r-history.json\"; filename*=UTF-8''caf%C3%A9%20%22x%22%2F%3B-r-history.json"
        );
    }
}
